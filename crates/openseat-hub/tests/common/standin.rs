//! Stand-ins for external services, in the test process: a GitHub (web
//! under `/gh`, API under `/gh-api`, downloads under `/codeload`), a
//! GitLab under `/gl` and a generic OAuth 2.0 server under `/o2`, served
//! over HTTPS with a certificate of a test-made authority, on 127.0.0.1.
//! The same server answers as `localhost`, the "second host" a download
//! is redirected to.
//!
//! Every request is recorded with its raw path and its `Authorization`
//! header, so that tests can say which token went where.

#![allow(dead_code)]

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::{Request, Response};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio_rustls::rustls;

/// Every token the stand-ins issue begins with this, so that a scan of
/// the Hub's output can find any of them.
pub const TOKEN_PREFIX: &str = "sbxtok";
pub const CLIENT_SECRET: &str = "sbxtok-client-secret-0001";

#[derive(Clone, Debug)]
pub struct Recorded {
    pub host: String,
    pub method: String,
    /// The path and query as sent, still percent-encoded.
    pub target: String,
    pub authorization: Option<String>,
    pub body: String,
}

#[derive(Clone, Debug)]
pub struct Account {
    pub id: String,
    pub name: String,
}

/// Where the GitHub archive answer sends the download.
#[derive(Clone, Debug)]
pub enum Redirect {
    /// To `https://localhost:<port>/codeload/<sha>`.
    Codeload,
    /// To this address.
    To(String),
    /// Through this many hops on the GitHub API host before codeload.
    Hops(u32),
}

pub struct State {
    pub requests: Vec<Recorded>,
    /// code -> (challenge, account, scopes)
    codes: HashMap<String, (String, Account, Option<String>)>,
    pub access: HashMap<String, Account>,
    pub refresh: HashMap<String, Account>,
    pub revoked: Vec<String>,
    pub refuse_revoke: bool,
    pub refuse_refresh: bool,
    /// The account the next authorization is for.
    pub account: Account,
    /// The scopes the next authorization grants, as the service writes
    /// them; `None` says nothing about scopes.
    pub granted: Option<String>,
    /// `expires_in` of `/o2` and `/gl` tokens.
    pub expires_in: i64,
    /// (repository as encoded in the path, name) -> sha
    pub branches: HashMap<(String, String), String>,
    /// (repository, name) -> sha of a commit, or of a tag object
    pub tags: HashMap<(String, String), String>,
    /// tag object sha -> commit sha
    pub tag_objects: HashMap<String, String>,
    pub archives: HashMap<String, Vec<u8>>,
    pub redirect: Redirect,
    /// Moves a branch to another commit as soon as its archive is asked
    /// for: (repository, branch, new sha).
    pub move_on_download: Option<(String, String, String)>,
    counter: u64,
    pub refreshes: u64,
    /// How long a refresh waits before it is answered.
    pub refresh_delay_ms: u64,
    /// A refresh answers without a new refresh token, and the one used
    /// stays good, as some services do.
    pub keep_refresh: bool,
    /// How long the exchange of a code waits before it is answered.
    pub exchange_delay_ms: u64,
    /// How long a download from `/codeload/` waits before it is answered.
    pub download_delay_ms: u64,
    /// GitHub's ref lookups are refused with this status, and this
    /// `Retry-After` in seconds if any.
    pub refuse_refs: Option<(u16, Option<u64>)>,
    /// Downloads from `/codeload/` answer `503`.
    pub downloads_unavailable: bool,
    /// Metadata documents by path: status, body, and the `Location` of a
    /// redirect.
    pub documents: HashMap<String, (u16, String, Option<String>)>,
    /// How long a metadata document waits before it is answered.
    pub document_delay_ms: u64,
    /// Paths (with their query) answered in chunks with no length given,
    /// as a service that streams its answer does.
    pub chunked: HashSet<String>,
}

pub struct StandIn {
    pub port: u16,
    pub state: Arc<Mutex<State>>,
    pub ca_file: PathBuf,
    _runtime: std::thread::JoinHandle<()>,
    stop: tokio::sync::watch::Sender<bool>,
}

fn fresh(state: &mut State, kind: &str) -> String {
    state.counter += 1;
    let mut random = [0u8; 12];
    getrandom::fill(&mut random).unwrap();
    format!(
        "{TOKEN_PREFIX}_{kind}_{}_{}",
        state.counter,
        URL_SAFE_NO_PAD.encode(random)
    )
}

pub fn tarball(top: &str, files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    for (name, data) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        builder
            .append_data(&mut header, format!("{top}/{name}"), *data)
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// A project's files under `top`, with one special entry beside them
/// under `special`: a symbolic link out of the tree, a hard link, or a
/// character device.
pub fn tarball_with(top: &str, files: &[(&str, &[u8])], special: &str, kind: Special) -> Vec<u8> {
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    for (name, data) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        builder
            .append_data(&mut header, format!("{top}/{name}"), *data)
            .unwrap();
    }
    let mut header = tar::Header::new_gnu();
    header.set_size(0);
    header.set_mode(0o644);
    let name = format!("{top}/{special}");
    match kind {
        Special::SymlinkOut => {
            header.set_entry_type(tar::EntryType::Symlink);
            builder
                .append_link(&mut header, &name, "../../../../etc/passwd")
                .unwrap();
        }
        Special::HardLink(target) => {
            header.set_entry_type(tar::EntryType::Link);
            builder
                .append_link(&mut header, &name, format!("{top}/{target}"))
                .unwrap();
        }
        Special::Device => {
            header.set_entry_type(tar::EntryType::Char);
            header.set_device_major(1).unwrap();
            header.set_device_minor(3).unwrap();
            builder.append_data(&mut header, &name, &[][..]).unwrap();
        }
    }
    builder.into_inner().unwrap().finish().unwrap()
}

#[derive(Clone, Copy, Debug)]
pub enum Special {
    SymlinkOut,
    HardLink(&'static str),
    Device,
}

/// A gzip tar with one entry whose name climbs out of the tree.
pub fn hostile_tarball() -> Vec<u8> {
    let mut raw = Vec::new();
    {
        let mut b = tar::Builder::new(&mut raw);
        let mut h = tar::Header::new_gnu();
        h.set_size(1);
        h.set_mode(0o644);
        h.set_entry_type(tar::EntryType::Regular);
        let name = b"top/../../etc/evil";
        h.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name);
        h.set_cksum();
        b.append(&h, &b"x"[..]).unwrap();
        b.finish().unwrap();
    }
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&raw).unwrap();
    gz.finish().unwrap()
}

fn reply(status: u16, body: impl Into<Bytes>, content_type: &str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", content_type)
        .body(Full::new(body.into()))
        .unwrap()
}

/// The same answer as chunks of 8 KiB with no `Content-Length`.
async fn in_chunks(response: Response<Full<Bytes>>) -> Response<BoxBody<Bytes, Infallible>> {
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    let frames: Vec<Result<hyper::body::Frame<Bytes>, Infallible>> = bytes
        .chunks(8192)
        .map(|c| Ok(hyper::body::Frame::data(Bytes::copy_from_slice(c))))
        .collect();
    Response::from_parts(
        parts,
        StreamBody::new(futures_util::stream::iter(frames)).boxed(),
    )
}

fn json(status: u16, value: serde_json::Value) -> Response<Full<Bytes>> {
    reply(status, value.to_string(), "application/json")
}

fn found(location: &str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(302)
        .header("location", location)
        .body(Full::new(Bytes::new()))
        .unwrap()
}

fn form(body: &str) -> BTreeMap<String, String> {
    url_pairs(body)
}

fn url_pairs(text: &str) -> BTreeMap<String, String> {
    text.split('&')
        .filter(|p| !p.is_empty())
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (decode(k), decode(v)))
        .collect()
}

pub fn decode(text: &str) -> String {
    let bytes = text.replace('+', " ").into_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn bearer(auth: &Option<String>) -> Option<String> {
    auth.as_deref()?.strip_prefix("Bearer ").map(str::to_owned)
}

impl StandIn {
    pub fn start(dir: &Path) -> StandIn {
        let _ = rustls::crypto::CryptoProvider::install_default(
            rustls::crypto::ring::default_provider(),
        );
        // The authority, and a certificate for both names.
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "stand-in authority");
        ca_params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let leaf_key = rcgen::KeyPair::generate().unwrap();
        let mut leaf_params =
            rcgen::CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
                .unwrap();
        leaf_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "localhost");
        leaf_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let leaf = leaf_params.signed_by(&leaf_key, &ca, &ca_key).unwrap();
        let ca_file = dir.join("standin-ca.pem");
        std::fs::write(&ca_file, ca.pem()).unwrap();
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State {
            requests: Vec::new(),
            codes: HashMap::new(),
            access: HashMap::new(),
            refresh: HashMap::new(),
            revoked: Vec::new(),
            refuse_revoke: false,
            refuse_refresh: false,
            account: Account {
                id: "1001".into(),
                name: "octo-alice".into(),
            },
            granted: None,
            expires_in: 3600,
            branches: HashMap::new(),
            tags: HashMap::new(),
            tag_objects: HashMap::new(),
            archives: HashMap::new(),
            redirect: Redirect::Codeload,
            move_on_download: None,
            counter: 0,
            refreshes: 0,
            refresh_delay_ms: 0,
            keep_refresh: false,
            exchange_delay_ms: 0,
            download_delay_ms: 0,
            refuse_refs: None,
            downloads_unavailable: false,
            documents: HashMap::new(),
            document_delay_ms: 0,
            chunked: HashSet::new(),
        }));
        let (stop, mut stopped) = tokio::sync::watch::channel(false);
        let shared = Arc::clone(&state);
        let runtime = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).unwrap();
                loop {
                    let accepted = tokio::select! {
                        a = listener.accept() => a,
                        _ = stopped.changed() => return,
                    };
                    let Ok((tcp, _)) = accepted else { continue };
                    let acceptor = acceptor.clone();
                    let state = Arc::clone(&shared);
                    tokio::spawn(async move {
                        let Ok(tls) = acceptor.accept(tcp).await else {
                            return;
                        };
                        let service = hyper::service::service_fn(move |req| {
                            let state = Arc::clone(&state);
                            async move {
                                let target = req
                                    .uri()
                                    .path_and_query()
                                    .map(|p| p.as_str().to_owned())
                                    .unwrap_or_default();
                                let response = handle(Arc::clone(&state), port, req).await;
                                let chunked = state.lock().unwrap().chunked.contains(&target);
                                Ok::<_, Infallible>(if chunked {
                                    in_chunks(response).await
                                } else {
                                    response.map(|body| body.boxed())
                                })
                            }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(hyper_util::rt::TokioIo::new(tls), service)
                            .await;
                    });
                }
            });
        });
        StandIn {
            port,
            state,
            ca_file,
            _runtime: runtime,
            stop,
        }
    }

    pub fn stop(&self) {
        let _ = self.stop.send(true);
    }

    pub fn base(&self) -> String {
        format!("https://127.0.0.1:{}", self.port)
    }

    /// The `[integrations]` table for a Hub that uses this stand-in.
    pub fn hub_config(&self) -> String {
        format!(
            "\n[integrations]\nallow_private_hosts = [\"127.0.0.1\", \"localhost\"]\n\
             ca_file = \"{ca}\"\n\n[integrations.download_hosts]\n\
             github = [\"localhost\", \"10.0.0.1\"]\n\n[integrations.testing]\n\
             github_url = \"{base}/gh\"\ngithub_api_url = \"{base}/gh-api\"\n",
            ca = self.ca_file.display(),
            base = self.base(),
        )
    }

    pub fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut self.state.lock().unwrap())
    }

    /// What the user's browser does at the service's authorization page:
    /// the user agrees, and the service sends the browser back. Returns
    /// the address the browser is sent to.
    pub fn authorize(&self, authorize_url: &str) -> String {
        let query = authorize_url.split_once('?').map_or("", |(_, q)| q);
        let q = url_pairs(query);
        let code = self.with(|s| {
            let code = format!("code-{}", fresh(s, "code"));
            let account = s.account.clone();
            let granted = s.granted.clone();
            s.codes.insert(
                code.clone(),
                (q["code_challenge"].clone(), account, granted),
            );
            code
        });
        format!(
            "{}?code={}&state={}",
            q["redirect_uri"],
            code,
            q.get("state").cloned().unwrap_or_default()
        )
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.with(|s| s.requests.clone())
    }

    /// How many times a GitHub ref was asked for.
    pub fn ref_lookups(&self) -> usize {
        self.with(|s| {
            s.requests
                .iter()
                .filter(|r| r.target.contains("/git/ref/"))
                .count()
        })
    }

    /// A token as a client that holds the refresh token would get it,
    /// spending that refresh token: what a Hub that stopped before storing
    /// the new tokens leaves behind.
    pub fn spend_refresh(&self, refresh: &str) -> bool {
        self.with(|s| s.refresh.remove(refresh).is_some())
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn handle(
    state: Arc<Mutex<State>>,
    port: u16,
    req: Request<hyper::body::Incoming>,
) -> Response<Full<Bytes>> {
    let host = req
        .headers()
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let method = req.method().as_str().to_owned();
    let target = req
        .uri()
        .path_and_query()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_default();
    let authorization = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body = req
        .into_body()
        .collect()
        .await
        .map(|b| String::from_utf8_lossy(&b.to_bytes()).into_owned())
        .unwrap_or_default();
    let (delay, exchange_delay, download_delay) = {
        let s = state.lock().unwrap();
        (s.refresh_delay_ms, s.exchange_delay_ms, s.download_delay_ms)
    };
    if delay > 0 && body.contains("grant_type=refresh_token") {
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
    }
    if exchange_delay > 0 && body.contains("grant_type=authorization_code") {
        tokio::time::sleep(std::time::Duration::from_millis(exchange_delay)).await;
    }
    if download_delay > 0 && target.starts_with("/codeload/") {
        tokio::time::sleep(std::time::Duration::from_millis(download_delay)).await;
    }
    let document_delay = state.lock().unwrap().document_delay_ms;
    if document_delay > 0 && target.contains("/.well-known/") {
        tokio::time::sleep(std::time::Duration::from_millis(document_delay)).await;
    }
    let mut s = state.lock().unwrap();
    s.requests.push(Recorded {
        host: host.clone(),
        method: method.clone(),
        target: target.clone(),
        authorization: authorization.clone(),
        body: body.clone(),
    });
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let query = url_pairs(query);
    let path = path.to_owned();
    let user = bearer(&authorization).and_then(|t| s.access.get(&t).cloned());

    // Metadata documents the test set.
    if method == "GET"
        && let Some((status, text, location)) = s.documents.get(target.as_str()).cloned()
    {
        return match location {
            Some(to) => found(&to),
            None => reply(status, text, "application/json"),
        };
    }

    // Token endpoints of the three services.
    if method == "POST"
        && (path == "/gh/login/oauth/access_token"
            || path == "/gl/oauth/token"
            || path == "/o2/token")
    {
        let f = form(&body);
        let github = path.starts_with("/gh");
        let basic_ok = authorization.as_deref().is_some_and(|a| {
            a.strip_prefix("Basic ")
                .and_then(|b| STANDARD.decode(b).ok())
                .is_some_and(|b| {
                    String::from_utf8_lossy(&b).ends_with(&format!(":{CLIENT_SECRET}"))
                })
        });
        let body_ok = f.get("client_secret").map(String::as_str) == Some(CLIENT_SECRET);
        if !(basic_ok || body_ok) {
            return json(401, serde_json::json!({"error": "invalid_client"}));
        }
        let (account, scopes) = match f.get("grant_type").map(String::as_str) {
            Some("authorization_code") => {
                let Some((challenge, account, scopes)) = s.codes.remove(&f["code"]) else {
                    return json(400, serde_json::json!({"error": "invalid_grant"}));
                };
                let verifier = f.get("code_verifier").cloned().unwrap_or_default();
                if URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())) != challenge {
                    return json(400, serde_json::json!({"error": "invalid_grant"}));
                }
                (account, scopes)
            }
            Some("refresh_token") => {
                s.refreshes += 1;
                if s.refuse_refresh {
                    return json(400, serde_json::json!({"error": "invalid_grant"}));
                }
                // Single use: a refresh token is spent by its use, unless
                // the service keeps it.
                let found = if s.keep_refresh {
                    s.refresh.get(&f["refresh_token"]).cloned()
                } else {
                    s.refresh.remove(&f["refresh_token"])
                };
                let Some(account) = found else {
                    return json(400, serde_json::json!({"error": "invalid_grant"}));
                };
                (account, None)
            }
            Some("client_credentials") => (
                Account {
                    id: "service".into(),
                    name: "service".into(),
                },
                f.get("scope").cloned(),
            ),
            _ => return json(400, serde_json::json!({"error": "unsupported_grant_type"})),
        };
        let access = fresh(&mut s, "access");
        s.access.insert(access.clone(), account.clone());
        let mut answer = serde_json::json!({ "access_token": access, "token_type": "bearer" });
        let kept =
            s.keep_refresh && f.get("grant_type").map(String::as_str) == Some("refresh_token");
        if kept {
            answer["expires_in"] = s.expires_in.into();
        } else if !github {
            let refresh = fresh(&mut s, "refresh");
            s.refresh.insert(refresh.clone(), account);
            answer["refresh_token"] = refresh.into();
            answer["expires_in"] = s.expires_in.into();
        }
        if let Some(scopes) = scopes {
            answer["scope"] = scopes.into();
        }
        return json(200, answer);
    }
    // Revocation.
    if (method == "DELETE" && path.starts_with("/gh-api/applications/"))
        || (method == "POST" && (path == "/gl/oauth/revoke" || path == "/o2/revoke"))
    {
        let token = if path.starts_with("/gh-api") {
            serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["access_token"].as_str().map(str::to_owned))
        } else {
            form(&body).get("token").cloned()
        }
        .unwrap_or_default();
        if s.refuse_revoke {
            return json(503, serde_json::json!({"message": "unavailable"}));
        }
        s.access.remove(&token);
        s.refresh.remove(&token);
        s.revoked.push(token);
        return reply(
            if path.starts_with("/gh-api") {
                204
            } else {
                200
            },
            "",
            "text/plain",
        );
    }
    // Accounts.
    if path == "/gh-api/user" || path == "/gl/api/v4/user" || path == "/o2/userinfo" {
        let Some(account) = user else {
            return json(401, serde_json::json!({"message": "Bad credentials"}));
        };
        let value = if path == "/o2/userinfo" {
            serde_json::json!({ "sub": account.id, "preferred_username": account.name })
        } else if path.starts_with("/gl") {
            serde_json::json!({ "id": account.id.parse::<u64>().unwrap_or(0), "username": account.name })
        } else {
            serde_json::json!({ "id": account.id.parse::<u64>().unwrap_or(0), "login": account.name })
        };
        return json(200, value);
    }
    // Downloads, on the second host: no token wanted.
    if let Some(sha) = path.strip_prefix("/codeload/") {
        if s.downloads_unavailable {
            return reply(503, "unavailable", "text/plain");
        }
        return match s.archives.get(sha) {
            Some(bytes) => reply(200, bytes.clone(), "application/x-gzip"),
            None => reply(404, "", "text/plain"),
        };
    }
    if let Some(rest) = path.strip_prefix("/hop/") {
        let n: u32 = rest.split('/').next().unwrap_or("0").parse().unwrap_or(0);
        let sha = rest.split('/').nth(1).unwrap_or("");
        let next = if n > 1 {
            format!("https://localhost:{port}/hop/{}/{sha}", n - 1)
        } else {
            format!("https://localhost:{port}/codeload/{sha}")
        };
        return found(&next);
    }
    if user.is_none()
        && (path.starts_with("/gh-api/repos/") || path.starts_with("/gl/api/v4/projects/"))
    {
        return json(401, serde_json::json!({"message": "Bad credentials"}));
    }
    // GitHub refs, tags and archives.
    if let Some(rest) = path.strip_prefix("/gh-api/repos/") {
        let mut parts = rest.splitn(3, '/');
        let repo = format!(
            "{}/{}",
            parts.next().unwrap_or(""),
            parts.next().unwrap_or("")
        );
        let rest = parts.next().unwrap_or("");
        if rest.starts_with("git/ref/")
            && let Some((status, retry_after)) = s.refuse_refs
        {
            let mut answer = Response::builder()
                .status(status)
                .header("content-type", "application/json");
            if let Some(seconds) = retry_after {
                answer = answer.header("retry-after", seconds.to_string());
            }
            return answer
                .body(Full::new(Bytes::from(r#"{"message":"slow down"}"#)))
                .unwrap();
        }
        if let Some(name) = rest.strip_prefix("git/ref/heads/") {
            return match s.branches.get(&(repo, name.to_owned())) {
                Some(sha) => json(
                    200,
                    serde_json::json!({"ref": format!("refs/heads/{name}"), "object": {"type": "commit", "sha": sha}}),
                ),
                None => json(404, serde_json::json!({"message": "Not Found"})),
            };
        }
        if let Some(name) = rest.strip_prefix("git/ref/tags/") {
            return match s.tags.get(&(repo, name.to_owned())) {
                Some(sha) => {
                    let kind = if s.tag_objects.contains_key(sha) {
                        "tag"
                    } else {
                        "commit"
                    };
                    json(
                        200,
                        serde_json::json!({"object": {"type": kind, "sha": sha}}),
                    )
                }
                None => json(404, serde_json::json!({"message": "Not Found"})),
            };
        }
        if let Some(sha) = rest.strip_prefix("git/tags/") {
            return match s.tag_objects.get(sha) {
                Some(commit) => json(
                    200,
                    serde_json::json!({"object": {"type": "commit", "sha": commit}}),
                ),
                None => json(404, serde_json::json!({"message": "Not Found"})),
            };
        }
        if let Some(sha) = rest.strip_prefix("tarball/") {
            if let Some((repo, branch, new)) = s.move_on_download.take() {
                s.branches.insert((repo, branch), new);
            }
            if !s.archives.contains_key(sha) {
                return json(404, serde_json::json!({"message": "Not Found"}));
            }
            return match s.redirect.clone() {
                Redirect::Codeload => found(&format!("https://localhost:{port}/codeload/{sha}")),
                Redirect::To(to) => found(&to),
                Redirect::Hops(n) => found(&format!("https://localhost:{port}/hop/{n}/{sha}")),
            };
        }
    }
    // GitLab.
    if let Some(rest) = path.strip_prefix("/gl/api/v4/projects/") {
        let (project, rest) = rest.split_once('/').unwrap_or((rest, ""));
        let project = decode(project);
        let commit_of = |sha: Option<&String>| match sha {
            Some(sha) => json(200, serde_json::json!({"commit": {"id": sha}})),
            None => json(404, serde_json::json!({"message": "404 Not Found"})),
        };
        if let Some(name) = rest.strip_prefix("repository/branches/") {
            return commit_of(s.branches.get(&(project, decode(name))));
        }
        if let Some(name) = rest.strip_prefix("repository/tags/") {
            return commit_of(s.tags.get(&(project, decode(name))));
        }
        if rest == "repository/archive.tar.gz" {
            let sha = query.get("sha").cloned().unwrap_or_default();
            return match s.archives.get(&sha) {
                Some(bytes) => reply(200, bytes.clone(), "application/x-gzip"),
                None => json(404, serde_json::json!({"message": "404 Not Found"})),
            };
        }
    }
    reply(
        404,
        format!("the stand-in has nothing at {path}"),
        "text/plain",
    )
}

/// A commit id of 40 hex digits made from a seed.
pub fn sha(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    digest[..20].iter().map(|b| format!("{b:02x}")).collect()
}

/// Tokens the stand-ins issued that appear in `text`.
pub fn tokens_in(text: &str) -> Vec<String> {
    let mut found = HashSet::new();
    let mut rest = text;
    while let Some(i) = rest.find(TOKEN_PREFIX) {
        let tail = &rest[i..];
        let end = tail
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(tail.len());
        found.insert(tail[..end].to_owned());
        rest = &tail[end.max(1)..];
    }
    let mut out: Vec<String> = found.into_iter().collect();
    out.sort();
    out
}
