//! The forward proxy that limits a build's network to the allowed package
//! hosts.
//!
//! One proxy per build. It serves `CONNECT` to the allowed hosts on port
//! 443 and nothing else. Everything it refuses is written to the build's
//! log, so that a publisher can see which host a package wanted.
//!
//! It listens in one of two places:
//!
//! *   on a loopback TCP port used by that build alone (`start`): the
//!     `process` backend, whose builds share the Hub's network;
//! *   on a Unix socket in the build's runtime directory (`start_unix`):
//!     the systemd backend. A build unit there has a network namespace
//!     with nothing in it; a relay inside the unit carries the build's
//!     proxy connections to this socket, and nothing else leaves the
//!     unit. So there the proxy's list of hosts is the whole policy.
//!
//! The proxy limits a build only where the build cannot reach the network
//! any other way. That is the build sandbox's `network_policy` protection;
//! on a backend without it, the proxy is a request, not a barrier.

use crate::logs;
use openseat_types::paths::BUILD_RELAY_PORT;
use std::collections::BTreeSet;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixListener};
use tokio::task::{JoinHandle, JoinSet};

/// The longest request head accepted.
const MAX_HEAD: usize = 8 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);

/// What a proxy serves.
#[derive(Clone, Debug)]
pub struct BuildProxyConfig {
    /// Host names, compared whole and without regard to case.
    pub allowed_hosts: Vec<String>,
    /// Ports a `CONNECT` may name. `[443]` outside tests.
    pub allowed_ports: Vec<u16>,
    /// The build log, where refusals are written.
    pub log: PathBuf,
    /// How long connecting to a package host may take.
    pub connect_timeout: Duration,
}

/// What a proxy saw, for classifying a failed build.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProxyReport {
    /// Hosts that were asked for and refused, in order, each once.
    pub denied: Vec<String>,
    /// Allowed hosts that could not be connected to.
    pub unreachable: Vec<String>,
}

/// The size of the build's log past which the proxy adds nothing: the
/// build's own output is kept at about 16 MiB (`logs::BUILD_ENDS`), and the proxy's lines have one
/// more MiB.
pub const NOTE_CAP: u64 = 17 << 20;

struct Shared {
    allowed_hosts: BTreeSet<String>,
    allowed_ports: Vec<u16>,
    log: PathBuf,
    connect_timeout: Duration,
    report: Mutex<ProxyReport>,
}

impl Shared {
    fn note(&self, line: &str) {
        // The log is for people; a failure to write it must not end a
        // connection that is otherwise fine. Past [`NOTE_CAP`] nothing is
        // added: a build that asks without end does not grow it (C138(1)).
        if std::fs::metadata(&self.log).is_ok_and(|m| m.len() >= NOTE_CAP) {
            return;
        }
        let _ = logs::append_line(&self.log, &format!("[proxy] {line}"));
    }

    fn record(&self, host: &str, denied: bool) {
        let mut report = self.report.lock().unwrap_or_else(|e| e.into_inner());
        let list = if denied {
            &mut report.denied
        } else {
            &mut report.unreachable
        };
        if !list.iter().any(|h| h == host) {
            list.push(host.to_owned());
        }
    }
}

/// A running proxy. It stops when `stop` is called or the value is dropped.
pub struct BuildProxy {
    port: u16,
    shared: Arc<Shared>,
    accept: JoinHandle<()>,
    /// The Unix socket's directory, made for this proxy and removed with
    /// it.
    socket_dir: Option<PathBuf>,
}

/// Where a proxy accepts connections.
enum Listener {
    Tcp(TcpListener),
    Unix(UnixListener),
}

impl BuildProxy {
    /// Starts a proxy for the allowed hosts on port 443.
    pub async fn start(allowed_hosts: Vec<String>, log: PathBuf) -> io::Result<Self> {
        Self::start_with(BuildProxyConfig {
            allowed_hosts,
            allowed_ports: vec![443],
            log,
            connect_timeout: Duration::from_secs(30),
        })
        .await
    }

    /// Starts a proxy for the allowed hosts on port 443 that listens on a
    /// Unix socket, for a build that has no network of its own. The
    /// socket's directory is made here, for this build alone, and removed
    /// when the proxy stops.
    pub async fn start_unix(
        allowed_hosts: Vec<String>,
        log: PathBuf,
        socket: PathBuf,
    ) -> io::Result<Self> {
        Self::start_unix_with(
            BuildProxyConfig {
                allowed_hosts,
                allowed_ports: vec![443],
                log,
                connect_timeout: Duration::from_secs(30),
            },
            socket,
        )
        .await
    }

    pub async fn start_unix_with(config: BuildProxyConfig, socket: PathBuf) -> io::Result<Self> {
        let dir = socket
            .parent()
            .filter(|dir| dir.parent().is_some())
            .ok_or_else(|| io::Error::other("the proxy's socket has no directory of its own"))?
            .to_path_buf();
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
            // Entered by a build's user on the way to its own directory;
            // listed by nobody but the Hub.
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o711))?;
        }
        // New, and the Hub's alone until the helper lets the build's user
        // in. A directory left by a build of the same id is not reused.
        remove_socket_dir(&dir);
        std::fs::create_dir(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let bound = UnixListener::bind(&socket).and_then(|listener| {
            // The directory decides who can connect: the helper gives it
            // to the build's group. The socket itself is open, because
            // the Hub cannot give a file to another user's group.
            std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666))?;
            Ok(listener)
        });
        let listener = match bound {
            Ok(listener) => listener,
            Err(e) => {
                remove_socket_dir(&dir);
                return Err(e);
            }
        };
        let mut proxy = Self::serve_on(config, Listener::Unix(listener), BUILD_RELAY_PORT);
        proxy.socket_dir = Some(dir);
        Ok(proxy)
    }

    /// A proxy on a Unix socket its caller bound, in a directory its
    /// caller made and removes (the `podman` kind's `b/<build>`, with
    /// C91's entries, 4.3-G): the relay inside the build listens on
    /// [`BUILD_RELAY_PORT`]. Must be called within a Tokio runtime.
    pub fn serve_unix(
        allowed_hosts: Vec<String>,
        log: PathBuf,
        listener: std::os::unix::net::UnixListener,
    ) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        let listener = UnixListener::from_std(listener)?;
        Ok(Self::serve_on(
            BuildProxyConfig {
                allowed_hosts,
                allowed_ports: vec![443],
                log,
                connect_timeout: Duration::from_secs(30),
            },
            Listener::Unix(listener),
            BUILD_RELAY_PORT,
        ))
    }

    pub async fn start_with(config: BuildProxyConfig) -> io::Result<Self> {
        // Loopback only, and a port the system chooses for this build.
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
        let port = listener.local_addr()?.port();
        Ok(Self::serve_on(config, Listener::Tcp(listener), port))
    }

    fn serve_on(config: BuildProxyConfig, listener: Listener, port: u16) -> Self {
        let shared = Arc::new(Shared {
            allowed_hosts: config
                .allowed_hosts
                .iter()
                .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
                .filter(|h| !h.is_empty())
                .collect(),
            allowed_ports: config.allowed_ports,
            log: config.log,
            connect_timeout: config.connect_timeout,
            report: Mutex::new(ProxyReport::default()),
        });
        let accept = tokio::spawn(accept_loop(listener, Arc::clone(&shared)));
        Self {
            port,
            shared,
            accept,
            socket_dir: None,
        }
    }

    /// The loopback port the build is pointed at: the proxy's own, or, for
    /// a proxy on a Unix socket, the port of the relay inside the build's
    /// unit.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The value for `HTTPS_PROXY`.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// What the proxy has seen so far.
    pub fn report(&self) -> ProxyReport {
        self.shared
            .report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Stops the proxy and every connection through it.
    pub async fn stop(mut self) -> ProxyReport {
        self.accept.abort();
        // Wait until the listener and the tunnels are really gone.
        let _ = (&mut self.accept).await;
        self.report()
    }
}

/// Removes a proxy's socket and its directory. The directory holds the
/// socket and nothing else; whatever else is there is left, and with it
/// the directory.
fn remove_socket_dir(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let _ = std::fs::remove_dir(dir);
}

impl Drop for BuildProxy {
    fn drop(&mut self) {
        self.accept.abort();
        if let Some(dir) = &self.socket_dir {
            remove_socket_dir(dir);
        }
    }
}

async fn accept_loop(listener: Listener, shared: Arc<Shared>) {
    // The connections live in this set, so that they end with the loop.
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            accepted = async {
                match &listener {
                    Listener::Tcp(tcp) => tcp.accept().await.map(|(stream, _)| {
                        let stream: Box<dyn Stream> = Box::new(stream);
                        stream
                    }),
                    Listener::Unix(unix) => unix.accept().await.map(|(stream, _)| {
                        let stream: Box<dyn Stream> = Box::new(stream);
                        stream
                    }),
                }
            } => match accepted {
                Ok(stream) => {
                    connections.spawn(serve(stream, Arc::clone(&shared)));
                }
                // Out of descriptors or the like: wait and go on.
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            },
            Some(_) = connections.join_next() => {}
        }
    }
}

/// A client's connection: from a TCP port or from a Unix socket.
trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// What a request head asks for.
#[derive(Debug, PartialEq, Eq)]
enum Request {
    Connect {
        host: String,
        port: u16,
    },
    /// A well-formed request that is not a `CONNECT`.
    Other {
        method: String,
        target: String,
    },
}

/// Parses the first line of a request head.
fn parse_request(head: &[u8]) -> Option<Request> {
    let line = head.split(|b| *b == b'\n').next()?;
    let line = std::str::from_utf8(line).ok()?.trim_end_matches('\r');
    let mut parts = line.split(' ');
    let (method, target, version) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || !version.starts_with("HTTP/1.") || method.is_empty() {
        return None;
    }
    if method != "CONNECT" {
        return Some(Request::Other {
            method: method.to_owned(),
            target: target.to_owned(),
        });
    }
    let (host, port) = target.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    let valid = !host.is_empty()
        && host.len() <= 253
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    valid.then(|| Request::Connect {
        host: host.trim_end_matches('.').to_ascii_lowercase(),
        port,
    })
}

async fn refuse(stream: &mut Box<dyn Stream>, status: &str, why: &str) {
    let answer = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{why}",
        why.len()
    );
    let _ = stream.write_all(answer.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn serve(mut stream: Box<dyn Stream>, shared: Arc<Shared>) {
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    let read_head = async {
        loop {
            if let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                return Some(end + 4);
            }
            if head.len() > MAX_HEAD {
                return None;
            }
            match stream.read(&mut buf).await {
                Ok(0) | Err(_) => return None,
                Ok(n) => head.extend_from_slice(&buf[..n]),
            }
        }
    };
    let Ok(Some(head_len)) = tokio::time::timeout(HEAD_TIMEOUT, read_head).await else {
        shared.note("refused a request that was not a complete HTTP request head");
        refuse(&mut stream, "400 Bad Request", "not an HTTP request\n").await;
        return;
    };
    let (host, port) = match parse_request(&head[..head_len]) {
        Some(Request::Connect { host, port }) => (host, port),
        Some(Request::Other { method, target }) => {
            shared.note(&format!(
                "refused `{} {}`: only CONNECT to the allowed hosts is served",
                method.escape_debug(),
                target.escape_debug()
            ));
            if let Some(host) = host_of_target(&target) {
                shared.record(&host, true);
            }
            refuse(
                &mut stream,
                "405 Method Not Allowed",
                "this proxy serves only CONNECT to the allowed package hosts\n",
            )
            .await;
            return;
        }
        None => {
            shared.note("refused a request whose first line could not be read");
            refuse(
                &mut stream,
                "400 Bad Request",
                "not a request this proxy reads\n",
            )
            .await;
            return;
        }
    };
    let port_allowed = shared.allowed_ports.contains(&port);
    if !shared.allowed_hosts.contains(&host) || !port_allowed {
        let (why, answer) = if port_allowed {
            (
                "not in `repositories.allowed_hosts`",
                "this host is not in the server's allowed package hosts\n",
            )
        } else {
            (
                "a build reaches port 443 only",
                "a build reaches port 443 only\n",
            )
        };
        shared.note(&format!("refused a connection to {host}:{port}: {why}"));
        let name = if port == 443 {
            host.clone()
        } else {
            format!("{host}:{port}")
        };
        shared.record(&name, true);
        refuse(&mut stream, "403 Forbidden", answer).await;
        return;
    }
    let connecting = TcpStream::connect((host.as_str(), port));
    let mut upstream = match tokio::time::timeout(shared.connect_timeout, connecting).await {
        Ok(Ok(upstream)) => upstream,
        Ok(Err(e)) => {
            shared.note(&format!("cannot connect to {host}:{port}: {e}"));
            shared.record(&host, false);
            refuse(
                &mut stream,
                "502 Bad Gateway",
                "cannot connect to the package host\n",
            )
            .await;
            return;
        }
        Err(_) => {
            shared.note(&format!("cannot connect to {host}:{port}: timed out"));
            shared.record(&host, false);
            refuse(
                &mut stream,
                "504 Gateway Timeout",
                "the package host did not answer\n",
            )
            .await;
            return;
        }
    };
    if stream
        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
        .await
        .is_err()
    {
        return;
    }
    // Bytes the client sent after the head belong to the tunnel.
    if head.len() > head_len && upstream.write_all(&head[head_len..]).await.is_err() {
        return;
    }
    let _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream).await;
}

/// The host a plain-HTTP proxy request names, for the report.
fn host_of_target(target: &str) -> Option<String> {
    let rest = target
        .strip_prefix("http://")
        .or_else(|| target.strip_prefix("https://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = host.split(':').next()?;
    let valid = !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    valid.then(|| host.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A TCP server on loopback that answers every connection by echoing
    /// what it receives, in upper case.
    async fn shouting_server() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut conn, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 256];
                    while let Ok(n) = conn.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let _ = conn.write_all(&buf[..n].to_ascii_uppercase()).await;
                    }
                });
            }
        });
        port
    }

    async fn proxy_for(hosts: &[&str], ports: &[u16], dir: &std::path::Path) -> BuildProxy {
        BuildProxy::start_with(BuildProxyConfig {
            allowed_hosts: hosts.iter().map(|h| (*h).to_owned()).collect(),
            allowed_ports: ports.to_vec(),
            log: dir.join("build.log"),
            connect_timeout: Duration::from_secs(5),
        })
        .await
        .unwrap()
    }

    /// Sends one request head through the proxy and returns the client's
    /// connection and the proxy's answer head.
    async fn request(proxy: &BuildProxy, head: &str) -> (TcpStream, String) {
        let mut client = TcpStream::connect(("127.0.0.1", proxy.port()))
            .await
            .unwrap();
        client.write_all(head.as_bytes()).await.unwrap();
        let mut answer = Vec::new();
        let mut byte = [0u8; 1];
        while !answer.ends_with(b"\r\n\r\n") {
            if client.read(&mut byte).await.unwrap() == 0 {
                break;
            }
            answer.push(byte[0]);
        }
        (client, String::from_utf8(answer).unwrap())
    }

    fn log(dir: &std::path::Path) -> String {
        std::fs::read_to_string(dir.join("build.log")).unwrap_or_default()
    }

    #[tokio::test]
    async fn a_connect_to_an_allowed_host_is_tunnelled() {
        let dir = tempfile::tempdir().unwrap();
        let target = shouting_server().await;
        let proxy = proxy_for(&["LocalHost"], &[target], dir.path()).await;
        let head =
            format!("CONNECT localhost:{target} HTTP/1.1\r\nHost: localhost:{target}\r\n\r\n");
        let (mut client, answer) = request(&proxy, &head).await;
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
        client.write_all(b"hello through the tunnel").await.unwrap();
        let mut buf = [0u8; 24];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"HELLO THROUGH THE TUNNEL");
        assert_eq!(proxy.stop().await, ProxyReport::default());
        assert_eq!(log(dir.path()), "", "nothing was refused");
    }

    #[tokio::test]
    async fn bytes_sent_with_the_request_head_reach_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = shouting_server().await;
        let proxy = proxy_for(&["localhost"], &[target], dir.path()).await;
        let head = format!("CONNECT localhost:{target} HTTP/1.1\r\n\r\nearly");
        let (mut client, answer) = request(&proxy, &head).await;
        assert!(answer.starts_with("HTTP/1.1 200 "));
        let mut buf = [0u8; 5];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"EARLY");
    }

    #[tokio::test]
    async fn a_connect_to_another_host_is_refused_and_logged() {
        let dir = tempfile::tempdir().unwrap();
        let target = shouting_server().await;
        let proxy = proxy_for(&["localhost"], &[target], dir.path()).await;
        for host in [
            "evil.example",
            // An allowed name as a part of another name is another host.
            "localhost.evil.example",
            "notlocalhost",
            // The address of an allowed host is not the allowed host.
            "127.0.0.1",
        ] {
            let head = format!("CONNECT {host}:{target} HTTP/1.1\r\n\r\n");
            let (mut client, answer) = request(&proxy, &head).await;
            assert!(answer.starts_with("HTTP/1.1 403 "), "{host}: {answer}");
            // The connection is closed, not tunnelled.
            let mut rest = Vec::new();
            client.read_to_end(&mut rest).await.unwrap();
            let _ = client.write_all(b"data").await;
            assert!(!String::from_utf8_lossy(&rest).contains("DATA"));
        }
        let text = log(dir.path());
        assert!(
            text.contains(&format!(
                "[proxy] refused a connection to evil.example:{target}"
            )),
            "{text}"
        );
        let report = proxy.stop().await;
        assert_eq!(report.denied.len(), 4);
        assert!(report.denied[0].starts_with("evil.example"));
        assert!(report.unreachable.is_empty());
    }

    #[tokio::test]
    async fn an_allowed_host_on_another_port_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let target = shouting_server().await;
        // The real rule: port 443 only.
        let proxy = BuildProxy::start(vec!["localhost".into()], dir.path().join("build.log"))
            .await
            .unwrap();
        let head = format!("CONNECT localhost:{target} HTTP/1.1\r\n\r\n");
        let (_client, answer) = request(&proxy, &head).await;
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
        assert!(
            log(dir.path()).contains(&format!(
                "refused a connection to localhost:{target}: a build reaches port 443 only"
            )),
            "{}",
            log(dir.path())
        );
        assert_eq!(proxy.report().denied, [format!("localhost:{target}")]);
        assert!(proxy.url().starts_with("http://127.0.0.1:"));
    }

    /// The same on the socket the backends with a sandbox use.
    #[tokio::test]
    async fn an_allowed_host_on_another_port_is_refused_on_a_socket() {
        let dir = tempfile::tempdir().unwrap();
        let target = shouting_server().await;
        let socket = dir.path().join("p/b/proxy.sock");
        let proxy = BuildProxy::start_unix(
            vec!["localhost".into()],
            dir.path().join("build.log"),
            socket.clone(),
        )
        .await
        .unwrap();
        let mut client = tokio::net::UnixStream::connect(&socket).await.unwrap();
        let head = format!("CONNECT localhost:{target} HTTP/1.1\r\n\r\n");
        client.write_all(head.as_bytes()).await.unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
        assert_eq!(proxy.report().denied, [format!("localhost:{target}")]);
    }

    #[tokio::test]
    async fn anything_but_connect_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let proxy = proxy_for(&["localhost"], &[443], dir.path()).await;
        let (_c, answer) = request(
            &proxy,
            "GET http://localhost/simple/ HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 405 "), "{answer}");
        let (_c, answer) = request(&proxy, "GET / HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(answer.starts_with("HTTP/1.1 405 "), "{answer}");
        for garbage in [
            "\r\n\r\n",
            "CONNECT localhost HTTP/1.1\r\n\r\n",
            "CONNECT localhost:99999 HTTP/1.1\r\n\r\n",
            "CONNECT [::1]:443 HTTP/1.1\r\n\r\n",
            "CONNECT user@localhost:443 HTTP/1.1\r\n\r\n",
            "CONNECT localhost:443 SPDY/3\r\n\r\n",
            "CONNECT  localhost:443 HTTP/1.1\r\n\r\n",
        ] {
            let (_c, answer) = request(&proxy, garbage).await;
            assert!(answer.starts_with("HTTP/1.1 400 "), "{garbage:?}: {answer}");
        }
        let text = log(dir.path());
        assert!(
            text.contains("refused `GET http://localhost/simple/`"),
            "{text}"
        );
        assert_eq!(proxy.stop().await.denied, ["localhost"]);
    }

    #[tokio::test]
    async fn an_endless_request_head_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let proxy = proxy_for(&["localhost"], &[443], dir.path()).await;
        let mut client = TcpStream::connect(("127.0.0.1", proxy.port()))
            .await
            .unwrap();
        let junk = vec![b'a'; MAX_HEAD * 2];
        // The proxy may close before everything is written.
        let _ = client.write_all(&junk).await;
        let mut answer = Vec::new();
        let _ = client.read_to_end(&mut answer).await;
        let text = String::from_utf8_lossy(&answer);
        assert!(
            text.is_empty() || text.starts_with("HTTP/1.1 400 "),
            "{text}"
        );
        assert!(log(dir.path()).contains("not a complete HTTP request head"));
    }

    #[tokio::test]
    async fn an_allowed_host_that_does_not_answer_is_reported_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        // A port nothing listens on: bind, note the port, close.
        let closed = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };
        let proxy = proxy_for(&["localhost"], &[closed], dir.path()).await;
        let head = format!("CONNECT localhost:{closed} HTTP/1.1\r\n\r\n");
        let (_client, answer) = request(&proxy, &head).await;
        assert!(answer.starts_with("HTTP/1.1 502 "), "{answer}");
        let report = proxy.stop().await;
        assert_eq!(report.unreachable, ["localhost"]);
        assert!(report.denied.is_empty());
        assert!(log(dir.path()).contains("cannot connect to localhost"));
    }

    #[tokio::test]
    async fn stopping_the_proxy_ends_its_tunnels_and_its_listener() {
        let dir = tempfile::tempdir().unwrap();
        let target = shouting_server().await;
        let proxy = proxy_for(&["localhost"], &[target], dir.path()).await;
        let port = proxy.port();
        let head = format!("CONNECT localhost:{target} HTTP/1.1\r\n\r\n");
        let (mut client, answer) = request(&proxy, &head).await;
        assert!(answer.starts_with("HTTP/1.1 200 "));
        proxy.stop().await;
        let mut buf = [0u8; 8];
        let _ = client.write_all(b"late").await;
        let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut buf))
            .await
            .expect("the tunnel was closed")
            .unwrap_or(0);
        assert_eq!(n, 0);
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    }

    #[tokio::test]
    async fn a_proxy_on_a_unix_socket_serves_the_same_rules_and_has_no_tcp_port() {
        let dir = tempfile::tempdir().unwrap();
        let target = shouting_server().await;
        let socket = dir.path().join("run/b/build-1/p");
        let proxy = BuildProxy::start_unix_with(
            BuildProxyConfig {
                allowed_hosts: vec!["localhost".into()],
                allowed_ports: vec![target],
                log: dir.path().join("build.log"),
                connect_timeout: Duration::from_secs(5),
            },
            socket.clone(),
        )
        .await
        .unwrap();
        // The build is pointed at the relay's port inside its own unit,
        // not at a port of the host: the proxy has none.
        assert_eq!(proxy.port(), BUILD_RELAY_PORT);
        assert_eq!(proxy.url(), "http://127.0.0.1:3128");
        // The directory is the Hub's alone until the helper opens it to
        // the build's group; its parent can be passed through, not listed.
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(socket.parent().unwrap()), 0o700);
        assert_eq!(mode(&dir.path().join("run/b")), 0o711);

        let request = |head: String| {
            let socket = socket.clone();
            async move {
                let mut client = tokio::net::UnixStream::connect(&socket).await.unwrap();
                client.write_all(head.as_bytes()).await.unwrap();
                let mut answer = Vec::new();
                let mut byte = [0u8; 1];
                while !answer.ends_with(b"\r\n\r\n") {
                    if client.read(&mut byte).await.unwrap() == 0 {
                        break;
                    }
                    answer.push(byte[0]);
                }
                (client, String::from_utf8(answer).unwrap())
            }
        };
        let (mut client, answer) =
            request(format!("CONNECT localhost:{target} HTTP/1.1\r\n\r\n")).await;
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
        client.write_all(b"through the socket").await.unwrap();
        let mut buf = [0u8; 18];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"THROUGH THE SOCKET");
        // A host that is not allowed is refused here as on a TCP port.
        let (_c, answer) = request("CONNECT evil.example:443 HTTP/1.1\r\n\r\n".into()).await;
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");
        let (_c, answer) = request("GET http://localhost/ HTTP/1.1\r\n\r\n".into()).await;
        assert!(answer.starts_with("HTTP/1.1 405 "), "{answer}");

        let report = proxy.stop().await;
        assert_eq!(report.denied, ["evil.example", "localhost"]);
        // The socket and its directory go with the proxy.
        assert!(!socket.exists());
        assert!(!socket.parent().unwrap().exists());
    }

    #[tokio::test]
    async fn a_socket_directory_left_by_an_earlier_build_is_not_reused() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("b/build-2/p");
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        // What an earlier proxy of this id left: a dead socket file, and a
        // directory open to a group.
        std::fs::write(&socket, b"").unwrap();
        std::fs::set_permissions(
            socket.parent().unwrap(),
            std::fs::Permissions::from_mode(0o770),
        )
        .unwrap();
        let proxy = BuildProxy::start_unix(vec![], dir.path().join("log"), socket.clone())
            .await
            .unwrap();
        let mode = std::fs::metadata(socket.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o700);
        assert!(tokio::net::UnixStream::connect(&socket).await.is_ok());
        drop(proxy);
        assert!(!socket.parent().unwrap().exists());

        // A socket with no directory of its own would put the whole
        // parent in front of a build.
        assert!(
            BuildProxy::start_unix(vec![], dir.path().join("log"), PathBuf::from("/p"))
                .await
                .is_err()
        );
    }

    #[test]
    fn request_lines_are_parsed_strictly() {
        assert_eq!(
            parse_request(b"CONNECT Files.PythonHosted.org.:443 HTTP/1.1\r\n"),
            Some(Request::Connect {
                host: "files.pythonhosted.org".into(),
                port: 443
            })
        );
        assert_eq!(parse_request(b"CONNECT a_b:443 HTTP/1.1\r\n"), None);
        assert_eq!(parse_request(b"CONNECT :443 HTTP/1.1\r\n"), None);
        assert_eq!(parse_request(b"\xff\xfe\r\n"), None);
    }
}
