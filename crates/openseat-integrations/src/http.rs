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

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::HeaderMap;
use reqwest::{Client, RequestBuilder, Url};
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
            let [first, second, ..] = a.octets();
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
        }
        IpAddr::V6(a) => {
            if let Some(v4) = a.to_ipv4_mapped() {
                return is_private(IpAddr::V4(v4));
            }
            let first = a.segments()[0];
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
#[derive(Debug)]
pub struct Answer {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Answer {
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or(serde_json::Value::Null)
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
}

impl Resolve for Guard {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().trim_end_matches('.').to_ascii_lowercase();
        let allowed = self.allowed.contains(&host);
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
                     `integrations.allow_private_hosts`"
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
    /// `integrations.allow_private_hosts`.
    pub allow_private_hosts: Vec<String>,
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

impl Outbound {
    pub fn new(config: &OutboundConfig) -> Result<Outbound, String> {
        let mut allowed: BTreeSet<String> = config
            .allow_private_hosts
            .iter()
            .map(|h| h.to_ascii_lowercase())
            .collect();
        let proxy = match &config.proxy {
            Some(url) => {
                // The proxy itself is the operator's choice, wherever it is.
                if let Some(host) = Url::parse(url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_owned))
                {
                    allowed.insert(host.to_ascii_lowercase());
                }
                Some(
                    reqwest::Proxy::all(url)
                        .map_err(|e| format!("`server.outbound_proxy` cannot be used: {e}"))?,
                )
            }
            None => None,
        };
        let allowed = Arc::new(allowed);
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
                    allowed: Arc::clone(&allowed),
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
                return Err(private_refusal(bare));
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
                    return Err(private_refusal(bare));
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
        private.then(|| match private_refusal(bare) {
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

    /// Downloads `url` into the file at `into`, with at most `limit` bytes.
    ///
    /// `headers` (the caller's token) go only to a URL whose host and port
    /// are `api`'s. A redirect is followed only to a host in
    /// `redirect_hosts`, at most [`MAX_REDIRECTS`] times, under the same
    /// rules as any call; the token never goes with it.
    pub async fn download(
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
            if same_origin(&url, api) {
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

fn private_refusal(host: &str) -> CallError {
    CallError::Refused(format!(
        "`{host}` is a loopback, link-local or private address; the Hub calls one only for a \
         host listed in `integrations.allow_private_hosts`"
    ))
}

/// A reqwest error as text, without the address, so that nothing of a
/// query can show.
fn unreachable(e: reqwest::Error) -> CallError {
    let e = e.without_url();
    let mut text = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(inner) = source {
        text.push_str(": ");
        text.push_str(&inner.to_string());
        source = inner.source();
    }
    if text.contains("integrations.allow_private_hosts") {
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
        ] {
            assert!(!is_private(public.parse().unwrap()), "{public}");
        }
    }

    fn outbound(allow: &[&str]) -> Outbound {
        let _ = rustls::crypto::CryptoProvider::install_default(
            rustls::crypto::ring::default_provider(),
        );
        Outbound::new(&OutboundConfig {
            allow_private_hosts: allow.iter().map(|h| (*h).to_owned()).collect(),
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
