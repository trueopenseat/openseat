//! The Hub's own calls to external services, under the rules of stage 2b
//! §2: HTTPS only; only to the hosts an integration names and the download
//! hosts; never to a loopback, link-local or private address unless the
//! operator listed the host; ten seconds and 1 MiB per call; through
//! `server.outbound_proxy` if set; no redirect followed except during a
//! download.
//!
//! The address rule is applied by the resolver the client connects with,
//! so it holds for the address actually connected to, and is applied again
//! to every redirect a download follows. A host written as an address is
//! checked before the call, since it is never resolved.

pub use reqwest::Url;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::HeaderMap;
use reqwest::{Client, RequestBuilder};
use std::collections::BTreeSet;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

/// The longest a call may take, and the longest a download may wait for
/// its next bytes.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// The largest answer read, except a download.
pub const MAX_ANSWER: usize = 1024 * 1024;
/// The most redirects a download follows.
pub const MAX_REDIRECTS: usize = 3;

/// Whether an address is one the Hub does not call unless its host is
/// listed in `integrations.allow_private_hosts`: loopback, private,
/// link-local, unique-local, shared, unspecified, broadcast or multicast.
pub fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => {
            let [first, second, third, _] = a.octets();
            a.is_loopback()
                || a.is_private()
                || a.is_link_local()
                || a.is_unspecified()
                || a.is_broadcast()
                || a.is_multicast()
                || a.is_documentation()
                || first == 0
                // 100.64.0.0/10, shared address space.
                || (first == 100 && (64..128).contains(&second))
                // 198.18.0.0/15, benchmarking.
                || (first == 198 && (second & 0xfe) == 18)
                // 192.0.0.0/24, protocol assignments.
                || (first == 192 && second == 0 && third == 0)
                // 240.0.0.0/4, reserved.
                || first >= 240
        }
        IpAddr::V6(a) => {
            if let Some(v4) = a.to_ipv4_mapped() {
                return is_private(IpAddr::V4(v4));
            }
            if let Some(v4) = embedded_ipv4(a) {
                return is_private(IpAddr::V4(v4));
            }
            let first = a.segments()[0];
            // 64:ff9b:1::/48 is for NAT64 inside a network (RFC 8215):
            // where the address of the IPv4 host sits in it depends on a
            // prefix length only that network knows, so all of it is
            // refused.
            if first == 0x64 && a.segments()[1] == 0xff9b && a.segments()[2] == 1 {
                return true;
            }
            a.is_loopback()
                || a.is_unspecified()
                || a.is_multicast()
                // fc00::/7, unique local.
                || (first & 0xfe00) == 0xfc00
                // fe80::/10, link-local; fec0::/10, the old site-local.
                || (first & 0xffc0) == 0xfe80
                || (first & 0xffc0) == 0xfec0
        }
    }
}

/// The IPv4 address inside an IPv6 address that carries one to an IPv4
/// host: NAT64 (`64:ff9b::/96`), 6to4 (`2002::/16`) and the old
/// IPv4-compatible form (`::a.b.c.d`). Connecting to such an address
/// reaches that IPv4 host, so the rule is applied to it.
fn embedded_ipv4(a: std::net::Ipv6Addr) -> Option<std::net::Ipv4Addr> {
    let s = a.segments();
    let v4 = |high: u16, low: u16| {
        let [a, b] = high.to_be_bytes();
        let [c, d] = low.to_be_bytes();
        std::net::Ipv4Addr::new(a, b, c, d)
    };
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return Some(v4(s[6], s[7]));
    }
    if s[0] == 0x2002 {
        return Some(v4(s[1], s[2]));
    }
    // `::` and `::1` are themselves, not IPv4-compatible addresses.
    if s[..6] == [0; 6] && (s[6] != 0 || s[7] > 1) {
        return Some(v4(s[6], s[7]));
    }
    None
}

/// Why a call was not made, or did not succeed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallError {
    /// A rule refused it: not HTTPS, a private address, a host not listed.
    Refused(String),
    /// The service could not be reached, or did not answer in time.
    Unreachable(String),
    /// The answer was larger than allowed.
    TooLarge,
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Refused(why) => write!(f, "the call was refused: {why}"),
            CallError::Unreachable(why) => write!(f, "the service could not be reached: {why}"),
            CallError::TooLarge => f.write_str("the service's answer is larger than allowed"),
        }
    }
}

/// An answer that was read whole.
pub struct Answer {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

// The body may hold tokens: `{:?}` shows only its length.
impl std::fmt::Debug for Answer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Answer")
            .field("status", &self.status)
            .field("body_len", &self.body.len())
            .finish_non_exhaustive()
    }
}

impl Answer {
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or(serde_json::Value::Null)
    }
}

/// What a post was answered, without the answer's body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Posted {
    pub status: u16,
    /// The seconds of a `Retry-After` that is a number of seconds.
    pub retry_after: Option<u64>,
}

/// Why a post got no answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PostError {
    /// The rule of private addresses refused it, before the call or at the
    /// connection. Holds the refusal, which names the key.
    AddressRefused(String),
    /// No connection could be made, or it was cut.
    Connect(String),
    /// No answer within [`CALL_TIMEOUT`].
    Timeout,
    /// The TLS handshake was refused, or the certificate was not accepted.
    Tls(String),
}

impl PostError {
    /// The word an event gives for the cause (§4): never the address.
    pub fn cause(&self) -> &'static str {
        match self {
            PostError::AddressRefused(_) => "address_refused",
            PostError::Connect(_) => "connect",
            PostError::Timeout => "timeout",
            PostError::Tls(_) => "tls",
        }
    }
}

fn post_error(e: reqwest::Error) -> PostError {
    if e.is_timeout() {
        return PostError::Timeout;
    }
    match unreachable(e) {
        CallError::Refused(why) => PostError::AddressRefused(why),
        CallError::Unreachable(text) => {
            let lower = text.to_ascii_lowercase();
            if lower.contains("certificate")
                || lower.contains("tls")
                || lower.contains("handshake")
                || lower.contains("invalid peer")
            {
                PostError::Tls(text)
            } else {
                PostError::Connect(text)
            }
        }
        CallError::TooLarge => PostError::Connect("the answer is larger than allowed".to_owned()),
    }
}

/// How a download ended, when it did not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadError {
    /// The service says there is no such archive.
    NotFound,
    /// Over the limit.
    TooLarge,
    /// The service could not be reached, refused the call, or a redirect
    /// was not followed.
    Unavailable(String),
}

/// Resolves a name and keeps only the addresses the Hub may connect to.
struct Guard {
    allowed: Arc<BTreeSet<String>>,
    /// The key an operator lists a private host under, named by the refusal.
    key: Arc<str>,
}

impl Resolve for Guard {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().trim_end_matches('.').to_ascii_lowercase();
        let allowed = self.allowed.contains(&host);
        let key = Arc::clone(&self.key);
        Box::pin(async move {
            let found: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let usable: Vec<SocketAddr> = found
                .into_iter()
                .filter(|a| allowed || !is_private(a.ip()))
                .collect();
            if usable.is_empty() {
                return Err(Box::new(io::Error::other(format!(
                    "`{host}` resolves to no address the Hub may call: a loopback, link-local \
                     or private address is used only for a host listed in \
                     `{key}`"
                )))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            let addrs: Addrs = Box::new(usable.into_iter());
            Ok(addrs)
        })
    }
}

/// What the client is built from.
#[derive(Clone, Debug, Default)]
pub struct OutboundConfig {
    /// `integrations.allow_private_hosts`; for the client of notifications,
    /// `notifications.allow_private_hosts`.
    pub allow_private_hosts: Vec<String>,
    /// The key the list above is under, as an operator writes it, which a
    /// refusal names. `None`: `integrations.allow_private_hosts`.
    pub private_hosts_key: Option<String>,
    /// `server.outbound_proxy`.
    pub proxy: Option<String>,
    /// The PEM text of `integrations.ca_file`.
    pub extra_roots: Option<Vec<u8>>,
}

/// The client for the Hub's calls to external services.
#[derive(Clone)]
pub struct Outbound {
    api: Client,
    download: Client,
    allowed: Arc<BTreeSet<String>>,
    key: Arc<str>,
    proxied: bool,
}

impl std::fmt::Debug for Outbound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Outbound")
            .field("allowed", &self.allowed)
            .field("proxied", &self.proxied)
            .finish_non_exhaustive()
    }
}

/// Chooses the TLS provider (`ring`) that the clients of this crate are
/// made with, unless one is chosen already. `reqwest` is built without a
/// provider, and building a client without one panics; so this is called
/// wherever a client is made, and no caller has to remember it. Idempotent,
/// and it never replaces the provider a program chose.
pub fn install_crypto_provider() {
    let _ =
        rustls::crypto::CryptoProvider::install_default(rustls::crypto::ring::default_provider());
}

impl Outbound {
    pub fn new(config: &OutboundConfig) -> Result<Outbound, String> {
        install_crypto_provider();
        let allowed: BTreeSet<String> = config
            .allow_private_hosts
            .iter()
            .map(|h| h.to_ascii_lowercase())
            .collect();
        // What the connector may reach: the hosts the operator listed, and the
        // proxy itself. The proxy host is not a listed target: a notification
        // or integration address naming it is judged like any other.
        let mut reach = allowed.clone();
        let proxy = match &config.proxy {
            Some(url) => {
                // The proxy itself is the operator's choice, wherever it is.
                if let Some(host) = Url::parse(url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_owned))
                {
                    reach.insert(host.to_ascii_lowercase());
                }
                Some(
                    reqwest::Proxy::all(url)
                        .map_err(|e| format!("`server.outbound_proxy` cannot be used: {e}"))?,
                )
            }
            None => None,
        };
        let allowed = Arc::new(allowed);
        let reach = Arc::new(reach);
        let key: Arc<str> = Arc::from(
            config
                .private_hosts_key
                .as_deref()
                .unwrap_or(INTEGRATIONS_PRIVATE_KEY),
        );
        let roots = match &config.extra_roots {
            Some(pem) => reqwest::Certificate::from_pem_bundle(pem)
                .map_err(|e| format!("`integrations.ca_file` holds no usable certificate: {e}"))?,
            None => Vec::new(),
        };
        let build = |download: bool| {
            let mut builder = Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(CALL_TIMEOUT)
                .https_only(true)
                .dns_resolver(Arc::new(Guard {
                    allowed: Arc::clone(&reach),
                    key: Arc::clone(&key),
                }))
                .user_agent(concat!("openseat-hub/", env!("CARGO_PKG_VERSION")));
            builder = if download {
                builder.read_timeout(CALL_TIMEOUT)
            } else {
                builder.timeout(CALL_TIMEOUT)
            };
            builder = match &proxy {
                Some(proxy) => builder.proxy(proxy.clone()),
                // Never a proxy from the environment: only the one the
                // operator configured.
                None => builder.no_proxy(),
            };
            if !roots.is_empty() {
                builder = builder.tls_certs_merge(roots.clone());
            }
            builder
                .build()
                .map_err(|e| format!("the HTTP client could not be set up: {e}"))
        };
        Ok(Outbound {
            api: build(false)?,
            download: build(true)?,
            allowed,
            key,
            proxied: proxy.is_some(),
        })
    }

    /// Whether the operator listed this host as one that may be private.
    pub fn private_allowed(&self, host: &str) -> bool {
        self.allowed.contains(&host.to_ascii_lowercase())
    }

    /// Checks a URL before it is called: `https`, no user name, and a host
    /// written as an address only if it is not private or is listed. Behind
    /// a proxy, which resolves names itself, the name is resolved here and
    /// refused if any of its addresses is private.
    pub async fn check(&self, url: &Url) -> Result<(), CallError> {
        if url.scheme() != "https" {
            return Err(CallError::Refused(format!(
                "`{}` is not an https address",
                shown(url)
            )));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(CallError::Refused(
                "an address must not hold a user name or password".to_owned(),
            ));
        }
        let host = url
            .host_str()
            .ok_or_else(|| CallError::Refused("the address has no host".to_owned()))?;
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        if self.private_allowed(bare) {
            return Ok(());
        }
        if let Ok(ip) = bare.parse::<IpAddr>() {
            if is_private(ip) {
                return Err(self.private_refusal(bare));
            }
            return Ok(());
        }
        if self.proxied {
            let port = url.port_or_known_default().unwrap_or(443);
            let found = tokio::net::lookup_host((bare, port))
                .await
                .map_err(|e| CallError::Unreachable(format!("`{bare}` cannot be resolved: {e}")))?;
            for addr in found {
                if is_private(addr.ip()) {
                    return Err(self.private_refusal(bare));
                }
            }
        }
        Ok(())
    }

    /// Why a host named by an integration must not be used: an address,
    /// or a name that resolves to one, that is private and not listed. A
    /// name that does not resolve now passes: the rule is applied again
    /// at every call.
    pub async fn host_problem(&self, host: &str) -> Option<String> {
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        if self.private_allowed(bare) {
            return None;
        }
        let private = match bare.parse::<IpAddr>() {
            Ok(ip) => is_private(ip),
            Err(_) => match tokio::net::lookup_host((bare, 443)).await {
                Ok(mut found) => found.any(|a| is_private(a.ip())),
                Err(_) => false,
            },
        };
        private.then(|| match self.private_refusal(bare) {
            CallError::Refused(why) => why,
            other => other.to_string(),
        })
    }

    /// A request on the client of ordinary calls.
    pub fn request(&self, method: reqwest::Method, url: Url) -> RequestBuilder {
        self.api.request(method, url)
    }

    /// Sends a request built by [`Outbound::request`] for `url`, and reads
    /// an answer of at most 1 MiB.
    pub async fn send(&self, url: &Url, request: RequestBuilder) -> Result<Answer, CallError> {
        self.check(url).await?;
        let mut response = request.send().await.map_err(unreachable)?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        if response
            .content_length()
            .is_some_and(|n| n > MAX_ANSWER as u64)
        {
            return Err(CallError::TooLarge);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(unreachable)? {
            if body.len() + chunk.len() > MAX_ANSWER {
                return Err(CallError::TooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Answer {
            status,
            headers,
            body,
        })
    }

    /// Posts `body` as JSON to `url` with `headers` and reports the status,
    /// reading none of the answer (a notification, §4). The address is
    /// checked as for any call, and then again by the connection itself; no
    /// redirect is followed, so a `3xx` is a status like any other; the call
    /// ends within [`CALL_TIMEOUT`]. A `Retry-After` in seconds is reported.
    pub async fn post_json(
        &self,
        url: &Url,
        headers: &[(&str, String)],
        body: Vec<u8>,
    ) -> Result<Posted, PostError> {
        self.check(url).await.map_err(|e| match e {
            CallError::Refused(why) => PostError::AddressRefused(why),
            other => PostError::Connect(other.to_string()),
        })?;
        let mut request = self
            .request(reqwest::Method::POST, url.clone())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(
                reqwest::header::USER_AGENT,
                concat!("OpenSeat-Hub/", env!("CARGO_PKG_VERSION")),
            )
            .body(body);
        for (name, value) in headers {
            request = request.header(*name, value.as_str());
        }
        let response = request.send().await.map_err(post_error)?;
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        Ok(Posted {
            status: response.status().as_u16(),
            retry_after,
        })
    }

    /// Downloads `url` into the file at `into`, with at most `limit` bytes.
    ///
    /// `headers` (the caller's token) go only with the first request, and
    /// only if its host and port are `api`'s. A redirect is followed only
    /// to a host in `redirect_hosts`, at most [`MAX_REDIRECTS`] times, under
    /// the same rules as any call; the token never goes with it, even to
    /// the API's own host. The whole download, redirects included, must
    /// end within `deadline`.
    #[allow(clippy::too_many_arguments)]
    pub async fn download(
        &self,
        url: Url,
        api: &Url,
        headers: HeaderMap,
        redirect_hosts: &[String],
        limit: u64,
        deadline: Duration,
        into: &Path,
    ) -> Result<u64, DownloadError> {
        match tokio::time::timeout(
            deadline,
            self.download_within(url, api, headers, redirect_hosts, limit, into),
        )
        .await
        {
            Ok(done) => done,
            Err(_) => Err(DownloadError::Unavailable(format!(
                "the download did not finish within {} seconds \
                 (`limits.source_download_time`)",
                deadline.as_secs()
            ))),
        }
    }

    async fn download_within(
        &self,
        url: Url,
        api: &Url,
        headers: HeaderMap,
        redirect_hosts: &[String],
        limit: u64,
        into: &Path,
    ) -> Result<u64, DownloadError> {
        let mut url = url;
        let mut redirects = 0;
        loop {
            self.check(&url)
                .await
                .map_err(|e| DownloadError::Unavailable(e.to_string()))?;
            let mut request = self.download.get(url.clone());
            if redirects == 0 && same_origin(&url, api) {
                request = request.headers(headers.clone());
            }
            let mut response = request
                .send()
                .await
                .map_err(|e| DownloadError::Unavailable(unreachable(e).to_string()))?;
            let status = response.status();
            if status.is_redirection() {
                redirects += 1;
                if redirects > MAX_REDIRECTS {
                    return Err(DownloadError::Unavailable(format!(
                        "the download was redirected more than {MAX_REDIRECTS} times"
                    )));
                }
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        DownloadError::Unavailable("a redirect named no address".to_owned())
                    })?;
                let next = url.join(location).map_err(|_| {
                    DownloadError::Unavailable("a redirect named an unusable address".to_owned())
                })?;
                let host = next.host_str().unwrap_or("").to_ascii_lowercase();
                let host = host.trim_start_matches('[').trim_end_matches(']');
                if !redirect_hosts.iter().any(|h| h.eq_ignore_ascii_case(host)) {
                    return Err(DownloadError::Unavailable(format!(
                        "the download was redirected to `{host}`, which is not one of this \
                         service's download hosts; the operator adds it to \
                         `integrations.download_hosts` if it belongs to the service"
                    )));
                }
                url = next;
                continue;
            }
            if status.as_u16() == 404 {
                return Err(DownloadError::NotFound);
            }
            if !status.is_success() {
                return Err(DownloadError::Unavailable(format!(
                    "the service answered {} to the download",
                    status.as_u16()
                )));
            }
            if response.content_length().is_some_and(|n| n > limit) {
                return Err(DownloadError::TooLarge);
            }
            let mut file = tokio::fs::File::create(into).await.map_err(|e| {
                DownloadError::Unavailable(format!("cannot write the archive: {e}"))
            })?;
            let mut written = 0u64;
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|e| DownloadError::Unavailable(unreachable(e).to_string()))?
            {
                written += chunk.len() as u64;
                if written > limit {
                    return Err(DownloadError::TooLarge);
                }
                file.write_all(&chunk).await.map_err(|e| {
                    DownloadError::Unavailable(format!("cannot write the archive: {e}"))
                })?;
            }
            file.flush().await.map_err(|e| {
                DownloadError::Unavailable(format!("cannot write the archive: {e}"))
            })?;
            return Ok(written);
        }
    }
}

/// The key of the integrations' list.
const INTEGRATIONS_PRIVATE_KEY: &str = "integrations.allow_private_hosts";

impl Outbound {
    fn private_refusal(&self, host: &str) -> CallError {
        CallError::Refused(format!(
            "`{host}` is a loopback, link-local or private address; the Hub calls one only for a \
             host listed in `{}`",
            self.key
        ))
    }
}

/// A reqwest error as text, without the address, so that nothing of a
/// query can show.
pub(crate) fn unreachable(e: reqwest::Error) -> CallError {
    let e = e.without_url();
    let mut text = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(inner) = source {
        text.push_str(": ");
        text.push_str(&inner.to_string());
        source = inner.source();
    }
    // Both keys a list of private hosts is under.
    if text.contains("allow_private_hosts") {
        return CallError::Refused(text);
    }
    CallError::Unreachable(text)
}

/// The scheme, host and port of a URL, for messages: never its path or
/// query.
pub fn shown(url: &Url) -> String {
    match url.port() {
        Some(port) => format!("{}://{}:{port}", url.scheme(), url.host_str().unwrap_or("")),
        None => format!("{}://{}", url.scheme(), url.host_str().unwrap_or("")),
    }
}

/// Whether two URLs have the same scheme, host and port.
pub fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str().map(str::to_ascii_lowercase) == b.host_str().map(str::to_ascii_lowercase)
        && a.port_or_known_default() == b.port_or_known_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_addresses_are_recognised() {
        for private in [
            "127.0.0.1",
            "127.1.2.3",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:10.1.2.3",
            // Benchmarking, protocol assignments, reserved.
            "198.18.0.1",
            "198.19.255.255",
            "192.0.0.8",
            "240.0.0.1",
            "250.1.2.3",
            // NAT64 of private addresses.
            "64:ff9b::7f00:1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b::10.0.0.1",
            // Local-use NAT64, whatever it holds.
            "64:ff9b:1::8.8.8.8",
            "64:ff9b:1:ffff::1",
            // 6to4 of private addresses.
            "2002:7f00:1::",
            "2002:a9fe:a9fe::1",
            "2002:c0a8:0101::",
            // IPv4-compatible forms of private addresses.
            "::127.0.0.1",
            "::10.1.2.3",
            "::169.254.169.254",
        ] {
            assert!(is_private(private.parse().unwrap()), "{private}");
        }
        for public in [
            "140.82.112.3",
            "8.8.8.8",
            "172.32.0.1",
            "100.128.0.1",
            "2606:50c0:8000::153",
            "::ffff:140.82.112.3",
            "198.20.0.1",
            "198.17.255.255",
            "192.0.1.1",
            "223.1.2.3",
            "64:ff9b::8c52:7003",
            "64:ff9b::8.8.8.8",
            "2002:8c52:7003::",
            "::8.8.8.8",
        ] {
            assert!(!is_private(public.parse().unwrap()), "{public}");
        }
    }

    fn outbound(allow: &[&str]) -> Outbound {
        Outbound::new(&OutboundConfig {
            allow_private_hosts: allow.iter().map(|h| (*h).to_owned()).collect(),
            private_hosts_key: None,
            proxy: None,
            extra_roots: None,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn only_https_and_no_private_address_unless_listed() {
        let out = outbound(&["10.1.2.3"]);
        let check = |u: &str| {
            let out = out.clone();
            let u = Url::parse(u).unwrap();
            async move { out.check(&u).await }
        };
        assert!(matches!(
            check("http://gitlab.example.com/").await,
            Err(CallError::Refused(_))
        ));
        assert!(matches!(
            check("https://user:pw@gitlab.example.com/").await,
            Err(CallError::Refused(_))
        ));
        for refused in [
            "https://127.0.0.1/",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]:8443/",
            "https://[fe80::1]/",
            "https://192.168.0.10/",
        ] {
            assert!(
                matches!(check(refused).await, Err(CallError::Refused(_))),
                "{refused}"
            );
        }
        check("https://10.1.2.3/").await.unwrap();
        check("https://8.8.8.8/").await.unwrap();
    }

    #[tokio::test]
    async fn a_name_that_resolves_to_loopback_is_not_connected_to() {
        let out = outbound(&[]);
        let url = Url::parse("https://localhost:9/x").unwrap();
        let err = out
            .send(&url, out.request(reqwest::Method::GET, url.clone()))
            .await
            .unwrap_err();
        match err {
            CallError::Refused(why) => {
                assert!(why.contains("allow_private_hosts"), "{why}")
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        // Listed, the same name is tried (and nothing listens there).
        let out = outbound(&["localhost"]);
        let err = out
            .send(&url, out.request(reqwest::Method::GET, url.clone()))
            .await
            .unwrap_err();
        assert!(matches!(err, CallError::Unreachable(_)), "{err:?}");
    }

    #[tokio::test]
    async fn the_proxy_host_is_not_a_listed_target() {
        let out = Outbound::new(&OutboundConfig {
            allow_private_hosts: Vec::new(),
            private_hosts_key: None,
            proxy: Some("http://10.9.8.7:3128".to_owned()),
            extra_roots: None,
        })
        .unwrap();
        assert!(!out.private_allowed("10.9.8.7"));
        let url = Url::parse("https://10.9.8.7/hook").unwrap();
        assert!(matches!(out.check(&url).await, Err(CallError::Refused(_))));
    }

    fn notifying(allow: &[&str]) -> Outbound {
        Outbound::new(&OutboundConfig {
            allow_private_hosts: allow.iter().map(|h| (*h).to_owned()).collect(),
            private_hosts_key: Some("notifications.allow_private_hosts".to_owned()),
            proxy: None,
            extra_roots: None,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn a_refusal_names_the_key_the_client_was_made_with() {
        // An address literal is refused before the call, a name at the
        // connection: both name the client's own key, never the other.
        for (out, key) in [
            (outbound(&[]), "integrations.allow_private_hosts"),
            (notifying(&[]), "notifications.allow_private_hosts"),
        ] {
            let other = if key.starts_with("notifications") {
                "integrations.allow_private_hosts"
            } else {
                "notifications.allow_private_hosts"
            };
            for target in ["https://127.0.0.1:9/x", "https://localhost:9/x"] {
                let url = Url::parse(target).unwrap();
                match out.post_json(&url, &[], b"{}".to_vec()).await {
                    Err(PostError::AddressRefused(why)) => {
                        assert!(why.contains(key), "{target}: {why}");
                        assert!(!why.contains(other), "{target}: {why}");
                    }
                    other => panic!("{target}: expected a refusal, got {other:?}"),
                }
            }
        }
    }

    #[tokio::test]
    async fn a_post_to_a_listed_host_that_nothing_listens_on_is_a_connect_failure() {
        let out = notifying(&["localhost"]);
        let url = Url::parse("https://localhost:9/x").unwrap();
        let err = out.post_json(&url, &[], b"{}".to_vec()).await.unwrap_err();
        assert_eq!(err.cause(), "connect", "{err:?}");
    }

    #[test]
    fn origins_compare_scheme_host_and_port() {
        let u = |s: &str| Url::parse(s).unwrap();
        assert!(same_origin(
            &u("https://API.example.com/a"),
            &u("https://api.example.com:443/b")
        ));
        assert!(!same_origin(
            &u("https://api.example.com/"),
            &u("https://api.example.com:8443/")
        ));
        assert!(!same_origin(
            &u("https://api.example.com/"),
            &u("https://codeload.example.com/")
        ));
        assert_eq!(
            shown(&u("https://h.example.com:8443/p?code=x")),
            "https://h.example.com:8443"
        );
    }
}
