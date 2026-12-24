//! The dashboard's address: its page and files, the policy its page
//! carries, the counter of policy violations browsers report, and the one
//! cross-origin permission the Hub's API gives it.
//!
//! The dashboard is a web application on a host name of its own
//! (`dashboard.host`), a different origin from the Hub's. It is off unless
//! `dashboard.enabled` is true. Its files are part of the Hub's binary: see
//! [`FILES`] and [`PAGE`]. The Hub serves nothing else on that host.
//!
//! The Hub's API tells a browser that this one origin may call it, without
//! cookies and never with `*` ([`cors`]). The Hub's own pages are guarded
//! apart, by [`crate::origin`].

use crate::state::App;
use axum::body::Body;
use axum::extract::{Request as AxumRequest, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Response, StatusCode, header};
use axum::middleware::Next;
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use openseat_store::HubStore;
use openseat_store::repo::AddressRepo;
use openseat_types::config::HubConfig;
use openseat_types::{Error, ErrorCode};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert};
use tokio_rustls::rustls::sign::CertifiedKey;

/// The page. `{{name}}` stands for the address of the file `name` of
/// [`FILES`], which has its hash in it; `{{hub_origin}}` for the Hub's origin.
const PAGE: &str = include_str!("../dashboard/index.html");

/// A file of the dashboard that is part of the binary.
struct Source {
    /// The name the page uses, such as `app.js`. The file is served as
    /// `/assets/<name before the dot>.<hash>.<extension>`.
    name: &'static str,
    content_type: &'static str,
    bytes: &'static [u8],
}

/// The files the page loads: what `dashboard/build.mjs` makes from the
/// TypeScript in `dashboard/src/` (see `docs/dashboard-build.md`).
const FILES: &[Source] = &[
    Source {
        name: "app.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../dashboard/app.js"),
    },
    Source {
        name: "tokens.css",
        content_type: "text/css; charset=utf-8",
        bytes: include_bytes!("../dashboard/tokens.css"),
    },
    Source {
        name: "app.css",
        content_type: "text/css; charset=utf-8",
        bytes: include_bytes!("../dashboard/app.css"),
    },
];

/// Where browsers send reports of violations of the page's policy.
pub const REPORT_PATH: &str = "/csp-report";
/// Where the files are, under their hashed names.
const ASSETS: &str = "/assets/";
/// The largest report the Hub reads.
const REPORT_LIMIT: usize = 16 * 1024;
/// The most reports one request is counted for.
const REPORTS_PER_REQUEST: usize = 20;
/// The most blocked origins counted apart for each rule. Others are counted
/// under `other` of the same rule, so a flood of made-up origins for one
/// rule never takes the place of another rule's count.
const MAX_BLOCKED_PER_DIRECTIVE: usize = 8;
/// The longest a blocked origin is kept.
const MAX_BLOCKED: usize = 100;

/// The rules of a policy that a report may name. Another name is counted
/// as `other`, so that a sender cannot make names.
const DIRECTIVES: &[&str] = &[
    "default-src",
    "script-src",
    "script-src-elem",
    "script-src-attr",
    "style-src",
    "style-src-elem",
    "style-src-attr",
    "img-src",
    "font-src",
    "connect-src",
    "media-src",
    "manifest-src",
    "child-src",
    "base-uri",
    "form-action",
    "frame-ancestors",
    "frame-src",
    "worker-src",
    "object-src",
    "navigate-to",
    "require-trusted-types-for",
    "trusted-types",
];
/// What a report says in place of an address, kept as it is.
const BLOCKED_KEYWORDS: &[&str] = &[
    "inline",
    "eval",
    "wasm-eval",
    "trusted-types-sink",
    "trusted-types-policy",
    "data",
    "blob",
    "about",
    "self",
    "ws",
    "wss",
];

/// A file ready to serve.
struct File {
    content_type: &'static str,
    bytes: &'static [u8],
}

/// What is served when the dashboard is on.
struct Served {
    host: String,
    /// The dashboard's own origin.
    origin: String,
    /// The page, with the addresses of the files in it.
    page: String,
    /// The policy of the page.
    policy: String,
    /// The files by address.
    files: HashMap<String, File>,
}

/// One kind of violation that was reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Violation {
    /// The rule of the policy, or `other`.
    pub directive: String,
    /// The origin that was blocked, a keyword such as `inline`, or `other`.
    pub blocked: String,
    pub count: u64,
}

/// The dashboard's part of [`App`].
#[derive(Default)]
pub struct Dashboard {
    served: Option<Served>,
    /// The reported violations, bounded to [`MAX_BLOCKED_PER_DIRECTIVE`] origins for each rule. They are
    /// kept in memory and are not written to the event log: anyone can
    /// send a report.
    violations: Mutex<BTreeMap<(String, String), u64>>,
}

/// What the Hub refuses to start with: the name the dashboard would be
/// served on is an address of a space already.
pub fn clash_message(host: &str, kind: &str) -> String {
    format!(
        "dashboard.host `{host}` is already an address of a space (kind `{kind}`). Give the \
         dashboard a name of its own, or remove that address."
    )
}

impl Dashboard {
    /// The dashboard of this configuration. The rules that need the
    /// configuration alone are those of `HubConfig::validate`; this one
    /// reads the database: the host must not be an address of a space.
    pub async fn open(config: &HubConfig, store: &HubStore) -> Result<Dashboard, String> {
        let Some(host) = config.dashboard.served_host() else {
            return Ok(Dashboard::default());
        };
        let found = store.address_by_value(host).await.map_err(|e| {
            format!("cannot look for dashboard.host `{host}` among the addresses: {e}")
        })?;
        if let Some(address) = found {
            return Err(clash_message(host, address.kind.as_str()));
        }
        let served = Served::new(config, host);
        tracing::info!("the dashboard is served at {}", served.origin);
        Ok(Dashboard {
            served: Some(served),
            violations: Mutex::default(),
        })
    }

    /// Whether `host` (as the request names it, without a port) is the
    /// dashboard's.
    pub fn is_host(&self, host: Option<&str>) -> bool {
        match (&self.served, host) {
            (Some(served), Some(host)) => served.host == host,
            _ => false,
        }
    }

    /// The violations reported so far, by rule and blocked origin.
    pub fn violations(&self) -> Vec<Violation> {
        let counted = self
            .violations
            .lock()
            .map(|k| k.clone())
            .unwrap_or_default();
        counted
            .into_iter()
            .map(|((directive, blocked), count)| Violation {
                directive,
                blocked,
                count,
            })
            .collect()
    }

    fn count(&self, directive: String, blocked: String) {
        let Ok(mut counted) = self.violations.lock() else {
            return;
        };
        let known = counted.contains_key(&(directive.clone(), blocked.clone()));
        let kept = counted
            .keys()
            .filter(|(d, b)| *d == directive && b != "other")
            .count();
        let key = if known || blocked == "other" || kept < MAX_BLOCKED_PER_DIRECTIVE {
            (directive, blocked)
        } else {
            (directive, "other".to_owned())
        };
        let n = counted.entry(key).or_insert(0);
        *n = n.saturating_add(1);
    }
}

/// Serves the Hub's certificate for the dashboard's host name and leaves
/// every other name to `inner`. The dashboard has no certificate of its
/// own: the Hub's must name it.
pub fn resolver(
    config: &HubConfig,
    hub: Arc<CertifiedKey>,
    inner: Arc<dyn ResolvesServerCert>,
) -> Arc<dyn ResolvesServerCert> {
    match config.dashboard.served_host() {
        Some(host) => Arc::new(WithDashboard {
            host: host.to_owned(),
            hub,
            inner,
        }),
        None => inner,
    }
}

#[derive(Debug)]
struct WithDashboard {
    host: String,
    hub: Arc<CertifiedKey>,
    inner: Arc<dyn ResolvesServerCert>,
}

impl ResolvesServerCert for WithDashboard {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        if hello
            .server_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(&self.host))
        {
            return Some(Arc::clone(&self.hub));
        }
        self.inner.resolve(hello)
    }
}

/// The address a file is served at: `/assets/app.<hash>.js`.
fn hashed_path(name: &str, bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let hash: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    let (stem, extension) = name.rsplit_once('.').unwrap_or((name, ""));
    format!("{ASSETS}{stem}.{hash}.{extension}")
}

/// The dashboard's origin, for example `https://dashboard.example.com`; `None`
/// when the dashboard is off.
pub fn origin(config: &HubConfig) -> Option<String> {
    let host = config.dashboard.served_host()?;
    let port = crate::config::public_port(config).map_or(String::new(), |p| format!(":{p}"));
    Some(format!("{}://{host}{port}", crate::config::scheme(config)))
}

/// The address the Hub sends a person to who works with the dashboard, after
/// signing in and by the links of its own pages (FE-37). `None` when the
/// dashboard is off, and when its name is still the example's, which leads
/// to nothing of this Hub.
pub fn landing(config: &HubConfig) -> Option<String> {
    if config.dashboard.is_left_from_example(config) {
        return None;
    }
    origin(config).map(|origin| format!("{origin}/"))
}

impl Served {
    fn new(config: &HubConfig, host: &str) -> Served {
        let origin = origin(config).unwrap_or_default();
        let mut page = PAGE.to_owned();
        let mut files = HashMap::new();
        for source in FILES {
            let path = hashed_path(source.name, source.bytes);
            page = page.replace(&format!("{{{{{}}}}}", source.name), &path);
            files.insert(
                path,
                File {
                    content_type: source.content_type,
                    bytes: source.bytes,
                },
            );
        }
        let hub_origin = crate::config::hub_origin(config);
        // The page says where the Hub is, as an origin the config made.
        page = page.replace(
            "{{hub_origin}}",
            &hub_origin.replace('&', "&amp;").replace('"', "&quot;"),
        );
        Served {
            host: host.to_owned(),
            policy: policy(&hub_origin),
            origin,
            page,
            files,
        }
    }
}

/// The policy of the dashboard's page (decision DB-21).
fn policy(hub_origin: &str) -> String {
    format!(
        "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
         font-src 'self'; connect-src {hub_origin}; base-uri 'none'; form-action 'none'; \
         frame-ancestors 'none'; frame-src 'none'; worker-src 'none'; object-src 'none'; \
         require-trusted-types-for 'script'; trusted-types openseat-dash; \
         report-uri {REPORT_PATH}"
    )
}

fn put(headers: &mut HeaderMap, name: &'static str, value: &'static str) {
    headers.insert(
        HeaderName::from_static(name),
        HeaderValue::from_static(value),
    );
}

/// What every answer of the dashboard's host carries.
fn marked(mut response: Response<Body>, https: bool) -> Response<Body> {
    let headers = response.headers_mut();
    put(headers, "x-content-type-options", "nosniff");
    put(headers, "referrer-policy", "no-referrer");
    put(headers, "cross-origin-resource-policy", "same-origin");
    if https {
        put(headers, "strict-transport-security", "max-age=31536000");
    }
    // Only the page declares a policy of its own.
    if !headers.contains_key(header::CONTENT_SECURITY_POLICY) {
        put(
            headers,
            "content-security-policy",
            "default-src 'none'; frame-ancestors 'none'",
        );
    }
    if !headers.contains_key(header::CACHE_CONTROL) {
        put(headers, "cache-control", "no-store");
    }
    response
}

fn plain(status: StatusCode, text: &'static str) -> Response<Body> {
    let mut response = Response::new(Body::from(text));
    *response.status_mut() = status;
    put(
        response.headers_mut(),
        "content-type",
        "text/plain; charset=utf-8",
    );
    response
}

fn page(served: &Served) -> Response<Body> {
    let mut response = Response::new(Body::from(served.page.clone()));
    let headers = response.headers_mut();
    put(headers, "content-type", "text/html; charset=utf-8");
    // The page is never kept; the files it names are, for a long time.
    put(headers, "cache-control", "no-store");
    if let Ok(policy) = HeaderValue::from_str(&served.policy) {
        headers.insert(header::CONTENT_SECURITY_POLICY, policy);
    }
    put(headers, "cross-origin-opener-policy", "same-origin");
    put(
        headers,
        "permissions-policy",
        "camera=(), microphone=(), geolocation=()",
    );
    put(headers, "x-frame-options", "DENY");
    response
}

fn file(file: &File) -> Response<Body> {
    let mut response = Response::new(Body::from(file.bytes));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(file.content_type),
    );
    put(
        headers,
        "cache-control",
        "public, max-age=31536000, immutable",
    );
    response
}

/// Answers a request for the dashboard's host, which
/// [`Dashboard::is_host`] said is it. Only `GET` and `HEAD` for the page and
/// its files, and `POST` for a report.
pub async fn handle(app: &App, request: Request<Incoming>, https: bool) -> Response<Body> {
    let Some(served) = &app.dashboard.served else {
        return marked(plain(StatusCode::NOT_FOUND, "Nothing here.\n"), https);
    };
    let path = request.uri().path().to_owned();
    let method = request.method().clone();
    let reading = method == Method::GET || method == Method::HEAD;
    let response = if path == REPORT_PATH {
        if method == Method::POST {
            report(app, request).await
        } else {
            not_allowed("POST")
        }
    } else if path == "/" {
        if reading {
            page(served)
        } else {
            not_allowed("GET, HEAD")
        }
    } else if let Some(found) = path
        .starts_with(ASSETS)
        .then(|| served.files.get(&path))
        .flatten()
    {
        if reading {
            file(found)
        } else {
            not_allowed("GET, HEAD")
        }
    } else {
        plain(StatusCode::NOT_FOUND, "Nothing here.\n")
    };
    marked(response, https)
}

type Request<B> = axum::http::Request<B>;

fn not_allowed(allow: &'static str) -> Response<Body> {
    let mut response = plain(
        StatusCode::METHOD_NOT_ALLOWED,
        "This address does not take this method.\n",
    );
    put(response.headers_mut(), "allow", allow);
    response
}

/// Counts what a browser reports. It sends the report in its own format,
/// `application/csp-report` for `report-uri`, or a list for `report-to`;
/// both are read.
async fn report(app: &App, request: Request<Incoming>) -> Response<Body> {
    let body = Limited::new(request.into_body(), REPORT_LIMIT);
    let Ok(collected) = body.collect().await else {
        return plain(StatusCode::PAYLOAD_TOO_LARGE, "The report is too large.\n");
    };
    let found = read_reports(&collected.to_bytes());
    if found.is_empty() {
        return plain(
            StatusCode::BAD_REQUEST,
            "This is not a report of a violation.\n",
        );
    }
    for (directive, blocked) in found {
        app.dashboard.count(directive, blocked);
    }
    plain(StatusCode::NO_CONTENT, "")
}

/// The (rule, blocked origin) of each report in a body, in either format.
fn read_reports(body: &[u8]) -> Vec<(String, String)> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let text =
        |v: &serde_json::Value, key: &str| v.get(key).and_then(|t| t.as_str()).map(str::to_owned);
    let mut found = Vec::new();
    if let Some(report) = value.get("csp-report") {
        let directive = text(report, "effective-directive")
            .or_else(|| text(report, "violated-directive"))
            .unwrap_or_default();
        let blocked = text(report, "blocked-uri").unwrap_or_default();
        found.push((directive_of(&directive), blocked_of(&blocked)));
    } else if let Some(list) = value.as_array() {
        for item in list.iter().take(REPORTS_PER_REQUEST) {
            if item.get("type").and_then(|t| t.as_str()) != Some("csp-violation") {
                continue;
            }
            let Some(body) = item.get("body") else {
                continue;
            };
            let directive = text(body, "effectiveDirective")
                .or_else(|| text(body, "violatedDirective"))
                .unwrap_or_default();
            let blocked = text(body, "blockedURL").unwrap_or_default();
            found.push((directive_of(&directive), blocked_of(&blocked)));
        }
    }
    found
}

fn directive_of(text: &str) -> String {
    let name = text
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if DIRECTIVES.contains(&name.as_str()) {
        name
    } else {
        "other".to_owned()
    }
}

/// The origin of a blocked address, or its keyword. The path is dropped: it
/// can hold anything and is not what an administrator needs.
fn blocked_of(text: &str) -> String {
    let text = text.trim().to_ascii_lowercase();
    if BLOCKED_KEYWORDS.contains(&text.as_str()) {
        return text;
    }
    if text.is_empty() {
        return "none".to_owned();
    }
    for scheme in ["https://", "http://"] {
        if let Some(rest) = text.strip_prefix(scheme) {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            let fine = !authority.is_empty()
                && authority
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'));
            if fine {
                let mut origin = format!("{scheme}{authority}");
                origin.truncate(MAX_BLOCKED);
                return origin;
            }
        }
    }
    "other".to_owned()
}

/// The words a browser may use in a call to the API from the dashboard.
const ALLOWED_METHODS: &str = "GET, POST, PUT, PATCH, DELETE";
const ALLOWED_HEADERS: &str = "Authorization, Content-Type, If-Match, Last-Event-ID";
const EXPOSED_HEADERS: &str = "X-Request-Id, X-OpenSeat-Request-Id, Retry-After, Location";

/// The one cross-origin permission of the Hub's API (decision DB-22).
///
/// With the dashboard on, an answer to a call of the API from the
/// dashboard's origin allows exactly that origin: never `*`, and never
/// credentials, so a browser sends no cookie with such a call and the call
/// carries a token. A preflight from the dashboard's origin is allowed; a
/// preflight from any other origin is refused. With the dashboard off the
/// Hub adds nothing.
pub async fn cors(
    State(app): State<Arc<App>>,
    request: AxumRequest,
    next: Next,
) -> axum::response::Response {
    let Some(allowed) = origin(&app.config) else {
        return next.run(request).await;
    };
    if !request.uri().path().starts_with("/api/") {
        return next.run(request).await;
    }
    let mut origins = request.headers().get_all(header::ORIGIN).iter();
    let from = origins.next().and_then(|o| o.to_str().ok()).map(str::trim);
    let one = origins.next().is_none();
    let is_dashboard = one && from.is_some_and(|o| o.eq_ignore_ascii_case(&allowed));
    let preflight = request.method() == Method::OPTIONS
        && request
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    let mut response = if preflight && !is_dashboard {
        let error = Error::new(
            ErrorCode::AuthOriginRefused,
            "Only the dashboard's origin may ask this API for permission to call it from a browser.",
        );
        crate::api::error_response(error.into(), None)
    } else if preflight {
        let mut response = axum::response::Response::new(Body::empty());
        *response.status_mut() = StatusCode::NO_CONTENT;
        let headers = response.headers_mut();
        put(headers, "access-control-allow-methods", ALLOWED_METHODS);
        put(headers, "access-control-allow-headers", ALLOWED_HEADERS);
        put(headers, "access-control-max-age", "600");
        response
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    headers.append(header::VARY, HeaderValue::from_static("origin"));
    if is_dashboard && let Ok(value) = HeaderValue::from_str(&allowed) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
        put(headers, "access-control-expose-headers", EXPOSED_HEADERS);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hashed_address_changes_with_the_content_and_keeps_the_extension() {
        let a = hashed_path("app.js", b"one");
        assert!(a.starts_with("/assets/app.") && a.ends_with(".js"), "{a}");
        assert_eq!(a, hashed_path("app.js", b"one"));
        assert_ne!(a, hashed_path("app.js", b"two"));
    }

    #[test]
    fn the_page_names_each_file_by_its_hashed_address_and_nothing_is_left_over() {
        let mut page = PAGE.to_owned();
        for source in FILES {
            let placeholder = format!("{{{{{}}}}}", source.name);
            assert!(page.contains(&placeholder), "{}", source.name);
            page = page.replace(&placeholder, &hashed_path(source.name, source.bytes));
        }
        assert!(page.contains("{{hub_origin}}"));
        page = page.replace("{{hub_origin}}", "https://hub.test");
        assert!(!page.contains("{{"), "{page}");
        assert!(!page.contains("<script>") && !page.contains("style="));
    }

    #[test]
    fn the_policy_is_the_one_of_the_decision() {
        assert_eq!(
            policy("https://hub.example.com"),
            "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
             font-src 'self'; connect-src https://hub.example.com; base-uri 'none'; \
             form-action 'none'; frame-ancestors 'none'; frame-src 'none'; worker-src 'none'; \
             object-src 'none'; require-trusted-types-for 'script'; \
             trusted-types openseat-dash; report-uri /csp-report"
        );
    }

    #[test]
    fn a_report_in_either_format_is_read_and_a_sender_cannot_make_names() {
        let old = br#"{"csp-report":{"effective-directive":"script-src-elem",
            "blocked-uri":"https://Evil.example.test/x.js?secret=1","violated-directive":"x"}}"#;
        assert_eq!(
            read_reports(old),
            [(
                "script-src-elem".to_owned(),
                "https://evil.example.test".to_owned()
            )]
        );
        let new = br#"[{"type":"csp-violation","body":{"effectiveDirective":"connect-src 'x'",
            "blockedURL":"inline"}},{"type":"other","body":{}}]"#;
        assert_eq!(
            read_reports(new),
            [("connect-src".to_owned(), "inline".to_owned())]
        );
        let odd = br#"{"csp-report":{"effective-directive":"made-up","blocked-uri":"javascript:alert(1)"}}"#;
        assert_eq!(
            read_reports(odd),
            [("other".to_owned(), "other".to_owned())]
        );
        assert!(read_reports(b"not json").is_empty());
        assert!(read_reports(b"{}").is_empty());
        assert_eq!(blocked_of(""), "none");
        assert_eq!(
            blocked_of(&format!("https://{}", "a".repeat(300))).len(),
            MAX_BLOCKED
        );
    }

    #[test]
    fn the_count_is_bounded_for_each_rule_apart() {
        let state = Dashboard::default();
        for n in 0..(MAX_BLOCKED_PER_DIRECTIVE + 50) {
            state.count(
                "script-src".to_owned(),
                format!("https://h{n}.example.test"),
            );
        }
        state.count(
            "script-src".to_owned(),
            "https://h0.example.test".to_owned(),
        );
        // Another rule still has all its own places.
        for n in 0..MAX_BLOCKED_PER_DIRECTIVE {
            state.count(
                "connect-src".to_owned(),
                format!("https://c{n}.example.test"),
            );
        }
        let counted = state.violations();
        fn rule<'a>(
            counted: &'a [Violation],
            directive: &'a str,
        ) -> impl Iterator<Item = &'a Violation> {
            counted.iter().filter(move |v| v.directive == directive)
        }
        let of = |directive| rule(&counted, directive);
        assert_eq!(of("script-src").count(), MAX_BLOCKED_PER_DIRECTIVE + 1);
        assert_eq!(of("connect-src").count(), MAX_BLOCKED_PER_DIRECTIVE);
        assert!(of("connect-src").all(|v| v.blocked != "other" && v.count == 1));
        let other = of("script-src").find(|v| v.blocked == "other").unwrap();
        assert_eq!(other.count, 50);
        let first = of("script-src")
            .find(|v| v.blocked == "https://h0.example.test")
            .unwrap();
        assert_eq!(first.count, 2);
    }
}
