//! The relay for a Hub outside the cluster: `openseat-agent relay`
//! (stage 6, §10.2, C87, piece 6.4-E).
//!
//! A Hub outside the cluster cannot reach pod addresses. The relay is a
//! small Deployment in the Hub's namespace that the Hub reaches at one
//! exposed endpoint. For each link the Hub opens one TCP connection to it,
//! completes an outer TLS 1.3 handshake with its member certificate and
//! sends one `open` frame naming a pod's address; the relay connects to the
//! pod's agent, answers `opened` (or `refused`) and then copies bytes both
//! ways until either side ends. The Hub's TLS to the agent runs inside
//! those bytes, so the relay holds no key of either side and sees no
//! plaintext: with the agent's binding of first contact (C86) it cannot
//! stand in for either side.
//!
//! *   **Who it accepts**: only a client certificate of an authority it was
//!     started with, within its validity, with `clientAuth`, naming its
//!     installation: the Hub's member certificate of §4, judged by the
//!     agent's own [`HubVerifier`]. Nothing else gets a byte.
//! *   **Before the handshake**: the agent's [`Preauth`] pool and handshake
//!     time-out, with limits of the relay's own (`max_preauth`,
//!     `max_preauth_per_ip`): every link of the Hub comes from the Hub's
//!     one address, so the agent's 4 per source would make a Hub's
//!     concurrent reconnects evict each other.
//! *   **Where it may connect**: in its own code, an IP address inside the
//!     pod ranges on the agent's port, and no loopback, link-local,
//!     unspecified, multicast or broadcast address and nothing in the
//!     service or node ranges, even where they overlap a pod range
//!     ([`check_target`]). No name is resolved. The chart's network rule
//!     is the second line.
//! *   **Its own certificate**: a key made in memory at start and a
//!     self-signed certificate. The Hub does not authenticate the relay
//!     (Q119): a party that stands in for it can drop connections and see
//!     which pod addresses the Hub reaches, and nothing else.
//!
//! The Hub's side of the same frames is [`ask_open`]; the Hub's outer
//! client configuration is [`outer_client_config`].

use crate::config::AGENT_PORT;
use crate::core::Preauth;
use crate::mux::keep_alive;
use crate::pki::{HubVerifier, Trust, provider};
use crate::proto::{self, ProtoError};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme};
use serde_json::{Value, json};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;

/// The relay's port by default (`network.relayPort`).
pub const RELAY_PORT: u16 = 7444;

/// The most the one `open` frame holds: a pod's address and an instance's
/// id are far smaller.
pub const MAX_OPEN_FRAME: usize = 4096;

/// The most `opened` and `refused` frames hold.
pub const MAX_ANSWER_FRAME: usize = 64 * 1024;

/// Why `open` was refused: the codes the relay answers with.
pub mod code {
    /// The frame is not one `open` with a text `to`.
    pub const BAD_OPEN: &str = "relay.bad_open";
    /// `to` is not an IP address and a port (no name is resolved).
    pub const BAD_TARGET: &str = "relay.bad_target";
    /// The port is not the agent's.
    pub const PORT: &str = "relay.port";
    /// Loopback, link-local, unspecified, multicast or broadcast.
    pub const ADDRESS_CLASS: &str = "relay.address_class";
    /// In the cluster's service or node ranges.
    pub const SERVICE_OR_NODE: &str = "relay.service_or_node";
    /// Not in a pod range.
    pub const OUTSIDE_PODS: &str = "relay.outside_pod_ranges";
    /// The connection to the pod did not complete.
    pub const UNREACHABLE: &str = "relay.unreachable";
    /// The relay is at its limit of connections.
    pub const BUSY: &str = "relay.busy";
}

// ---------------------------------------------------------------- ranges

/// An address range: a network with its prefix length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cidr {
    net: IpAddr,
    bits: u8,
}

impl Cidr {
    /// An address, or a network with its prefix length, of either version.
    /// A bare address is a /32 or a /128. Refused, as the chart refuses:
    /// the whole address space, an IPv4-mapped IPv6 address, a network
    /// with host bits set, a leading zero, a dotted tail in IPv6.
    pub fn parse(text: &str) -> Result<Cidr, String> {
        let bad = || {
            format!(
                "`{text}` is not an IPv4 or IPv6 address or CIDR (for example 192.0.2.20, \
                 198.51.100.0/28 or 2001:db8::20)"
            )
        };
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (text, None),
        };
        let ip: IpAddr = address.parse().map_err(|_| bad())?;
        let width: u8 = if ip.is_ipv4() { 32 } else { 128 };
        let bits = match prefix {
            None => width,
            Some(p) => {
                let digits = !p.is_empty()
                    && p.len() <= 3
                    && p.bytes().all(|b| b.is_ascii_digit())
                    && (p == "0" || !p.starts_with('0'));
                if !digits {
                    return Err(bad());
                }
                let bits: u8 = p.parse().map_err(|_| bad())?;
                if bits > width {
                    return Err(bad());
                }
                bits
            }
        };
        if let IpAddr::V6(v6) = ip {
            if v6.to_ipv4_mapped().is_some() {
                return Err(format!(
                    "`{text}` is an IPv4-mapped IPv6 address: name the IPv4 address instead"
                ));
            }
            if address.contains('.') {
                return Err(bad());
            }
        }
        if bits == 0 {
            return Err(format!("`{text}` is the whole address space"));
        }
        let cidr = Cidr { net: ip, bits };
        if cidr.masked() != ip {
            return Err(format!(
                "`{text}` has host bits set: write the network form {}/{bits}",
                cidr.masked()
            ));
        }
        Ok(cidr)
    }

    fn masked(&self) -> IpAddr {
        match self.net {
            IpAddr::V4(v4) => {
                let mask = u32::MAX << (32 - u32::from(self.bits));
                IpAddr::V4((u32::from(v4) & mask).into())
            }
            IpAddr::V6(v6) => {
                let mask = u128::MAX << (128 - u32::from(self.bits));
                IpAddr::V6((u128::from(v6) & mask).into())
            }
        }
    }

    /// Whether `ip` is in the range. An address of the other version is
    /// not.
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.net, ip) {
            (IpAddr::V4(n), IpAddr::V4(a)) => {
                let mask = u32::MAX << (32 - u32::from(self.bits));
                u32::from(n) & mask == u32::from(a) & mask
            }
            (IpAddr::V6(n), IpAddr::V6(a)) => {
                let mask = u128::MAX << (128 - u32::from(self.bits));
                u128::from(n) & mask == u128::from(a) & mask
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for Cidr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.net, self.bits)
    }
}

/// Parses a list of ranges, one a line (empty lines and `#` lines are
/// skipped).
pub fn parse_ranges(text: &str) -> Result<Vec<Cidr>, String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(Cidr::parse)
        .collect()
}

/// What the relay may connect to, and what it never may.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ranges {
    /// The content pods' addresses (`outside.podRanges`).
    pub pods: Vec<Cidr>,
    /// The cluster's service range (`outside.serviceRanges`).
    pub services: Vec<Cidr>,
    /// The cluster's node addresses (`outside.nodeRanges`).
    pub nodes: Vec<Cidr>,
}

/// Judges the address an `open` names (C87 "Where it may connect"): the
/// text must be an IP address and a port with no name to resolve, the port
/// must be `agent_port`, the address must be none of loopback, link-local,
/// unspecified, multicast or broadcast (an IPv4-mapped IPv6 address is
/// judged as the IPv4 address it carries), none of the service and node
/// ranges, even where they overlap a pod range, and in a pod range.
///
/// Returns the address to connect to, or the code and words of the refusal.
pub fn check_target(
    to: &str,
    agent_port: u16,
    ranges: &Ranges,
) -> Result<SocketAddr, (&'static str, String)> {
    let Ok(addr) = to.parse::<SocketAddr>() else {
        return Err((
            code::BAD_TARGET,
            "`to` is an IP address and a port, `<address>:<port>`: no name is resolved".to_owned(),
        ));
    };
    if addr.port() != agent_port {
        return Err((
            code::PORT,
            format!("only the agent's port {agent_port} is opened"),
        ));
    }
    let ip = addr.ip().to_canonical();
    let class = match ip {
        IpAddr::V4(v4) if v4.is_loopback() => Some("loopback"),
        IpAddr::V4(v4) if v4.is_link_local() => Some("link-local"),
        IpAddr::V4(v4) if v4.is_unspecified() => Some("unspecified"),
        IpAddr::V4(v4) if v4.is_multicast() => Some("multicast"),
        IpAddr::V4(v4) if v4.is_broadcast() => Some("broadcast"),
        IpAddr::V6(v6) if v6.is_loopback() => Some("loopback"),
        IpAddr::V6(v6) if v6.segments()[0] & 0xffc0 == 0xfe80 => Some("link-local"),
        IpAddr::V6(v6) if v6.is_unspecified() => Some("unspecified"),
        IpAddr::V6(v6) if v6.is_multicast() => Some("multicast"),
        _ => None,
    };
    if let Some(class) = class {
        return Err((
            code::ADDRESS_CLASS,
            format!("a {class} address is never opened"),
        ));
    }
    if ranges
        .services
        .iter()
        .chain(&ranges.nodes)
        .any(|r| r.contains(ip))
    {
        return Err((
            code::SERVICE_OR_NODE,
            "an address of the cluster's service or node ranges is never opened".to_owned(),
        ));
    }
    if !ranges.pods.iter().any(|r| r.contains(ip)) {
        return Err((
            code::OUTSIDE_PODS,
            "the address is in none of the content pods' ranges".to_owned(),
        ));
    }
    Ok(SocketAddr::new(ip, addr.port()))
}

// ---------------------------------------------------------------- config

/// Handshakes the relay lets wait at once, and from one source. Not the
/// agent's 16 and 4: every link of the Hub comes from the Hub's one
/// address (the network rule admits no other), so a source cap that low
/// would make a Hub's concurrent reconnects evict each other. A certificate
/// the relay does not accept is still shown the door at the first frame.
pub const DEFAULT_MAX_PENDING: usize = 512;
pub const DEFAULT_MAX_PENDING_PER_SOURCE: usize = 256;
/// The most authorities a relay is started with (the Hub keeps at most
/// four).
pub const MAX_AUTHORITIES: usize = 4;

/// What the relay is started with.
#[derive(Clone)]
pub struct RelayConfig {
    /// The installation's id; a Hub certificate must name it.
    pub installation: String,
    /// The Hub's authority certificates, PEM, at most four.
    pub authorities: Vec<String>,
    pub listen: SocketAddr,
    /// The agent's port: the only port it opens.
    pub agent_port: u16,
    pub ranges: Ranges,
    /// From the first byte to the end of the TLS handshake.
    pub handshake_timeout: Duration,
    /// Unauthenticated handshakes at once, in all, and from one source.
    pub max_preauth: usize,
    pub max_preauth_per_ip: usize,
    /// From the handshake to the `open` frame.
    pub open_timeout: Duration,
    /// For the connection to the pod.
    pub connect_timeout: Duration,
    /// Authenticated connections at once. They have slots of their own.
    pub max_connections: usize,
    /// For tests only: where the connection to a pod that [`check_target`]
    /// accepted is really made, so that a test names a pod address the
    /// rules allow and the relay reaches a stand-in on loopback. The
    /// judgment is of the address `open` names, never of this one. The
    /// binary never sets it.
    pub redirect: Option<Arc<dyn Fn(SocketAddr) -> SocketAddr + Send + Sync>>,
    /// Where the one line of each connection goes: default, standard
    /// error.
    pub log: Arc<dyn Fn(String) + Send + Sync>,
}

impl std::fmt::Debug for RelayConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayConfig")
            .field("installation", &self.installation)
            .field("listen", &self.listen)
            .field("agent_port", &self.agent_port)
            .field("ranges", &self.ranges)
            .finish_non_exhaustive()
    }
}

impl RelayConfig {
    pub fn new(
        installation: &str,
        authorities: Vec<String>,
        listen: SocketAddr,
        ranges: Ranges,
    ) -> RelayConfig {
        RelayConfig {
            installation: installation.to_owned(),
            authorities,
            listen,
            agent_port: AGENT_PORT,
            ranges,
            handshake_timeout: Duration::from_secs(3),
            max_preauth: DEFAULT_MAX_PENDING,
            max_preauth_per_ip: DEFAULT_MAX_PENDING_PER_SOURCE,
            open_timeout: Duration::from_secs(10),
            connect_timeout: Duration::from_secs(5),
            max_connections: 4096,
            redirect: None,
            log: Arc::new(|line| eprintln!("{line}")),
        }
    }

    /// The configuration from the files the chart's ConfigMap mounts in
    /// `dir`: `installation`, `authorities.pem` (one to four certificates),
    /// `pod-ranges`, `service-ranges` and `node-ranges` (one range a line).
    /// All of them are required and none may be empty: a relay without
    /// the ranges it must never open would be a door.
    pub fn from_dir(
        dir: &Path,
        listen: SocketAddr,
        agent_port: u16,
    ) -> Result<RelayConfig, String> {
        let read = |name: &str| -> Result<String, String> {
            std::fs::read_to_string(dir.join(name))
                .map_err(|e| format!("{}: {e}", dir.join(name).display()))
        };
        let installation = read("installation")?.trim().to_owned();
        if installation.is_empty() {
            return Err("`installation` is empty".to_owned());
        }
        let authorities = split_pem(&read("authorities.pem")?);
        if authorities.is_empty() {
            return Err("`authorities.pem` holds no certificate".to_owned());
        }
        if authorities.len() > MAX_AUTHORITIES {
            return Err(format!(
                "`authorities.pem` holds {} certificates: at most {MAX_AUTHORITIES} authorities",
                authorities.len()
            ));
        }
        let ranges_of = |name: &str| -> Result<Vec<Cidr>, String> {
            let list = parse_ranges(&read(name)?).map_err(|e| format!("`{name}`: {e}"))?;
            if list.is_empty() {
                return Err(format!("`{name}` names no range"));
            }
            Ok(list)
        };
        let ranges = Ranges {
            pods: ranges_of("pod-ranges")?,
            services: ranges_of("service-ranges")?,
            nodes: ranges_of("node-ranges")?,
        };
        let mut cfg = RelayConfig::new(&installation, authorities, listen, ranges);
        cfg.agent_port = agent_port;
        Ok(cfg)
    }
}

/// The certificates of a PEM text, each as its own text.
pub fn split_pem(text: &str) -> Vec<String> {
    const END: &str = "-----END CERTIFICATE-----";
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(END) {
        let (one, after) = rest.split_at(i + END.len());
        let one = one.trim();
        if one.starts_with("-----BEGIN CERTIFICATE-----") {
            out.push(format!("{one}\n"));
        }
        rest = after;
    }
    out
}

// ---------------------------------------------------------------- server

/// A running relay. Dropping it does not stop it; [`RunningRelay::stop`]
/// does.
pub struct RunningRelay {
    addr: SocketAddr,
    trust: Arc<Trust>,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    opened: Arc<AtomicU64>,
    refused: Arc<AtomicU64>,
}

impl RunningRelay {
    /// The address the relay listens on.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// The fingerprints of the authorities held, sorted: what `opened`
    /// lists.
    pub fn authorities(&self) -> Vec<String> {
        self.trust.fingerprints()
    }

    /// Connections that were opened to a pod, and `open` frames refused.
    pub fn counts(&self) -> (u64, u64) {
        (
            self.opened.load(Ordering::Relaxed),
            self.refused.load(Ordering::Relaxed),
        )
    }

    /// Ends the relay: the listener and every connection it carries.
    pub async fn stop(self) {
        self.shutdown.cancel();
        let _ = self.task.await;
    }

    /// Waits until the relay is stopped.
    pub async fn wait(&self) {
        self.shutdown.cancelled().await;
    }

    pub fn token(&self) -> CancellationToken {
        self.shutdown.clone()
    }
}

fn invalid(m: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, m.into())
}

async fn bind(addr: SocketAddr) -> io::Result<TcpListener> {
    // Every address: the IPv6 wildcard first (dual-stack where the host
    // allows it), the IPv4 wildcard otherwise, as the agent does.
    if addr == SocketAddr::from(([0, 0, 0, 0], addr.port()))
        && let Ok(l) = TcpListener::bind(SocketAddr::from(([0u16; 8], addr.port()))).await
    {
        return Ok(l);
    }
    TcpListener::bind(addr).await
}

/// Starts the relay.
pub async fn start(cfg: RelayConfig) -> io::Result<RunningRelay> {
    if cfg.authorities.is_empty() {
        return Err(invalid(
            "the relay needs at least one authority certificate",
        ));
    }
    if cfg.ranges.pods.is_empty() || cfg.ranges.services.is_empty() || cfg.ranges.nodes.is_empty() {
        return Err(invalid(
            "the relay needs the pod, service and node ranges, each at least one",
        ));
    }
    let prov = provider();
    let trust = Arc::new(Trust::new(prov.clone()));
    for pem in &cfg.authorities {
        trust
            .add_pem(pem)
            .map_err(|e| invalid(format!("authority: {e}")))?;
    }
    // A key made in memory and a self-signed certificate: the Hub does not
    // authenticate the relay (Q119).
    let (cert, key) = self_signed().map_err(invalid)?;
    let verifier = Arc::new(HubVerifier::new(
        trust.clone(),
        cfg.installation.clone(),
        prov.clone(),
    ));
    let mut tls = ServerConfig::builder_with_provider(prov)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| invalid(e.to_string()))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![cert], key)
        .map_err(|e| invalid(e.to_string()))?;
    tls.send_tls13_tickets = 0;
    let acceptor = TlsAcceptor::from(Arc::new(tls));
    let tcp = bind(cfg.listen).await?;
    let addr = tcp.local_addr()?;
    let shutdown = CancellationToken::new();
    let opened = Arc::new(AtomicU64::new(0));
    let refused = Arc::new(AtomicU64::new(0));
    let shared = Arc::new(Shared {
        cfg,
        trust: trust.clone(),
        shutdown: shutdown.clone(),
        opened: opened.clone(),
        refused: refused.clone(),
    });
    let task = tokio::spawn(accept_loop(shared, tcp, acceptor));
    Ok(RunningRelay {
        addr,
        trust,
        shutdown,
        task,
        opened,
        refused,
    })
}

fn self_signed() -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>), String> {
    use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(|e| e.to_string())?;
    let mut params = CertificateParams::new(vec!["openseat-relay.invalid".to_owned()])
        .map_err(|e| e.to_string())?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "openseat-relay");
    params.distinguished_name = dn;
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::minutes(5);
    params.not_after = now + time::Duration::days(3650);
    let cert = params.self_signed(&key).map_err(|e| e.to_string())?;
    Ok((
        cert.der().clone(),
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
    ))
}

struct Shared {
    cfg: RelayConfig,
    trust: Arc<Trust>,
    shutdown: CancellationToken,
    opened: Arc<AtomicU64>,
    refused: Arc<AtomicU64>,
}

async fn accept_loop(sh: Arc<Shared>, tcp: TcpListener, acceptor: TlsAcceptor) {
    let admitted = Arc::new(Semaphore::new(sh.cfg.max_connections));
    let pre = Preauth::new(sh.cfg.max_preauth, sh.cfg.max_preauth_per_ip);
    loop {
        let (s, peer) = tokio::select! {
            _ = sh.shutdown.cancelled() => return,
            r = tcp.accept() => match r {
                Ok(x) => x,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
        };
        let _ = keep_alive(&s);
        // Handshakes that have shown no certificate have a small pool of
        // their own; when it is full the oldest is cancelled for this one.
        let guard = pre.enter(peer.ip());
        let (sh, acceptor, admitted) = (sh.clone(), acceptor.clone(), admitted.clone());
        tokio::spawn(async move {
            serve(sh, acceptor, s, peer, guard, admitted).await;
        });
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// An instance's id as the log may hold it: printable ASCII of the kinds
/// an id is made of, at most 64 characters, nothing that ends a line.
fn log_safe(text: &str) -> String {
    let cut: String = text
        .chars()
        .take(64)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':') {
                c
            } else {
                '?'
            }
        })
        .collect();
    cut
}

async fn refuse<W: AsyncWrite + Unpin>(sh: &Shared, w: &mut W, c: &str, message: &str) {
    sh.refused.fetch_add(1, Ordering::Relaxed);
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        proto::write_msg(
            w,
            &json!({"type": "refused", "code": c, "message": message}),
        ),
    )
    .await;
    let _ = w.shutdown().await;
}

async fn serve(
    sh: Arc<Shared>,
    acceptor: TlsAcceptor,
    tcp: TcpStream,
    peer: SocketAddr,
    pre: crate::core::PreauthGuard,
    admitted: Arc<Semaphore>,
) {
    let _ = tcp.set_nodelay(true);
    let cfg = &sh.cfg;
    let evicted = pre.evicted();
    let tls = tokio::select! {
        _ = evicted.cancelled() => return,
        _ = sh.shutdown.cancelled() => return,
        r = tokio::time::timeout(cfg.handshake_timeout, acceptor.accept(tcp)) => match r {
            Ok(Ok(t)) => t,
            _ => return,
        },
    };
    drop(pre);
    let (mut rd, mut wr) = tokio::io::split(tls);
    let Ok(_permit) = admitted.try_acquire_owned() else {
        (cfg.log)(format!(
            "openseat-relay: at={} peer={} instance=- to=- refused={} in=0 out=0",
            now_secs(),
            peer.ip(),
            code::BUSY
        ));
        refuse(
            &sh,
            &mut wr,
            code::BUSY,
            "the relay holds as many connections as it takes",
        )
        .await;
        return;
    };
    // TLS 1.3 completes on the client's side before the certificate is
    // judged: nothing is read here before the first frame, and a
    // certificate that fails ends the connection at that read.
    let frame = tokio::select! {
        _ = sh.shutdown.cancelled() => return,
        m = tokio::time::timeout(cfg.open_timeout, proto::read_msg_max(&mut rd, MAX_OPEN_FRAME)) => match m {
            Ok(Ok((m, _))) => m,
            _ => return,
        },
    };
    if frame.get("type").and_then(Value::as_str) == Some("list") {
        // The authorities it holds, with no pod opened: what `rotate-keys`
        // asks before step 2.
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            proto::write_msg(
                &mut wr,
                &json!({"type": "listed", "authorities": sh.trust.fingerprints()}),
            ),
        )
        .await;
        let _ = wr.shutdown().await;
        return;
    }
    let started = tokio::time::Instant::now();
    let instance = log_safe(frame.get("instance").and_then(Value::as_str).unwrap_or("-"));
    let to = match (
        frame.get("type").and_then(Value::as_str),
        frame.get("to").and_then(Value::as_str),
    ) {
        (Some("open"), Some(to)) if to.len() <= 64 => to.to_owned(),
        _ => {
            (cfg.log)(format!(
                "openseat-relay: at={} peer={} instance={instance} to=- refused={} in=0 out=0",
                now_secs(),
                peer.ip(),
                code::BAD_OPEN
            ));
            refuse(
                &sh,
                &mut wr,
                code::BAD_OPEN,
                "the first frame is one `open` naming `to`",
            )
            .await;
            return;
        }
    };
    let target = match check_target(&to, cfg.agent_port, &cfg.ranges) {
        Ok(t) => t,
        Err((c, message)) => {
            (cfg.log)(format!(
                "openseat-relay: at={} peer={} instance={instance} to={} refused={c} in=0 out=0",
                now_secs(),
                peer.ip(),
                log_safe(&to)
            ));
            refuse(&sh, &mut wr, c, &message).await;
            return;
        }
    };
    let dial = cfg.redirect.as_ref().map_or(target, |f| f(target));
    let pod = match tokio::time::timeout(cfg.connect_timeout, TcpStream::connect(dial)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            (cfg.log)(format!(
                "openseat-relay: at={} peer={} instance={instance} to={target} refused={} \
                 in=0 out=0 error={:?}",
                now_secs(),
                peer.ip(),
                code::UNREACHABLE,
                e.kind()
            ));
            refuse(
                &sh,
                &mut wr,
                code::UNREACHABLE,
                "the pod's agent did not accept the connection",
            )
            .await;
            return;
        }
        Err(_) => {
            (cfg.log)(format!(
                "openseat-relay: at={} peer={} instance={instance} to={target} refused={} \
                 in=0 out=0 error=timeout",
                now_secs(),
                peer.ip(),
                code::UNREACHABLE
            ));
            refuse(
                &sh,
                &mut wr,
                code::UNREACHABLE,
                "the pod's agent did not answer in time",
            )
            .await;
            return;
        }
    };
    let _ = pod.set_nodelay(true);
    let _ = keep_alive(&pod);
    let answer = json!({"type": "opened", "authorities": sh.trust.fingerprints()});
    if proto::write_msg(&mut wr, &answer).await.is_err() {
        return;
    }
    sh.opened.fetch_add(1, Ordering::Relaxed);
    let (mut pod_rd, mut pod_wr) = pod.into_split();
    let to_pod = Arc::new(AtomicU64::new(0));
    let from_pod = Arc::new(AtomicU64::new(0));
    // Both ways until either ends, and then the other.
    let how = tokio::select! {
        _ = sh.shutdown.cancelled() => "the relay stopped".to_owned(),
        r = pump(&mut rd, &mut pod_wr, &to_pod) => ended("the Hub", "the pod", r),
        r = pump(&mut pod_rd, &mut wr, &from_pod) => ended("the pod", "the Hub", r),
    };
    // What the other way still holds is flushed before both close.
    let _ = tokio::time::timeout(Duration::from_secs(2), wr.shutdown()).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), pod_wr.shutdown()).await;
    (cfg.log)(format!(
        "openseat-relay: at={} peer={} instance={instance} to={target} opened=1 in={} out={} \
         ended=\"{how}\" secs={}",
        now_secs(),
        peer.ip(),
        to_pod.load(Ordering::Relaxed),
        from_pod.load(Ordering::Relaxed),
        started.elapsed().as_secs()
    ));
}

/// How one way ended.
enum Way {
    /// The reader ended.
    Ended,
    /// The reader failed. A TLS stream that ends with no close notice is an
    /// end, not a failure.
    ReadFailed(io::ErrorKind),
    WriteFailed(io::ErrorKind),
}

/// The words of the log for how a way ended: `from` is the side that read.
fn ended(from: &str, to: &str, way: Way) -> String {
    match way {
        Way::Ended | Way::ReadFailed(io::ErrorKind::UnexpectedEof) => format!("{from} ended it"),
        Way::ReadFailed(kind) => format!("{from}'s connection broke ({kind})"),
        Way::WriteFailed(kind) => format!("{to}'s connection broke ({kind})"),
    }
}

/// Copies until the reader ends, counting what passed.
async fn pump<R, W>(r: &mut R, w: &mut W, count: &AtomicU64) -> Way
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        let n = match r.read(&mut buf).await {
            Ok(0) => return Way::Ended,
            Ok(n) => n,
            Err(e) => return Way::ReadFailed(e.kind()),
        };
        if let Err(e) = w.write_all(&buf[..n]).await {
            return Way::WriteFailed(e.kind());
        }
        if let Err(e) = w.flush().await {
            return Way::WriteFailed(e.kind());
        }
        count.fetch_add(n as u64, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------- client

/// The relay's answer to `open`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// The relay connected to the pod: from the next byte, the pod's.
    /// `authorities` are the fingerprints the relay holds, which the Hub
    /// does not authenticate (an advisory list, C87).
    Opened {
        authorities: Vec<String>,
    },
    Refused {
        code: String,
        message: String,
    },
}

/// Sends the one `open` frame and reads the answer. The words of a
/// refusal are cut to what a line holds.
pub async fn ask_open<S>(
    s: &mut S,
    to: &str,
    instance: &str,
    within: Duration,
) -> Result<Answer, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let open = json!({"type": "open", "to": to, "instance": instance});
    let exchange = async {
        proto::write_msg(s, &open).await?;
        proto::read_msg_max(s, MAX_ANSWER_FRAME)
            .await
            .map(|(m, _)| m)
    };
    let answer = match tokio::time::timeout(within, exchange).await {
        Err(_) => return Err("the relay did not answer in time".to_owned()),
        Ok(Err(ProtoError::Eof)) => return Err("the relay closed the connection".to_owned()),
        Ok(Err(e)) => return Err(e.to_string()),
        Ok(Ok(m)) => m,
    };
    let text = |k: &str, max: usize| -> String {
        answer
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_control())
            .take(max)
            .collect()
    };
    match answer.get("type").and_then(Value::as_str) {
        Some("opened") => Ok(Answer::Opened {
            authorities: answer
                .get("authorities")
                .and_then(Value::as_array)
                .map(|l| {
                    l.iter()
                        .filter_map(Value::as_str)
                        .take(16)
                        .map(|f| f.chars().take(128).collect())
                        .collect()
                })
                .unwrap_or_default(),
        }),
        Some("refused") => Ok(Answer::Refused {
            code: text("code", 64),
            message: text("message", 256),
        }),
        other => Err(format!(
            "the relay's answer is {:?}, not `opened` or `refused`",
            other.map(|t| t.chars().take(32).collect::<String>())
        )),
    }
}

/// Sends one `list` frame and reads the fingerprints of the authorities the
/// relay holds: no pod is opened. The list is the relay's own word.
pub async fn ask_list<S>(s: &mut S, within: Duration) -> Result<Vec<String>, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let exchange = async {
        proto::write_msg(s, &json!({"type": "list"})).await?;
        proto::read_msg_max(s, MAX_ANSWER_FRAME)
            .await
            .map(|(m, _)| m)
    };
    let answer = match tokio::time::timeout(within, exchange).await {
        Err(_) => return Err("the relay did not answer in time".to_owned()),
        Ok(Err(ProtoError::Eof)) => return Err("the relay closed the connection".to_owned()),
        Ok(Err(e)) => return Err(e.to_string()),
        Ok(Ok(m)) => m,
    };
    match answer.get("type").and_then(Value::as_str) {
        Some("listed") => Ok(answer
            .get("authorities")
            .and_then(Value::as_array)
            .map(|l| {
                l.iter()
                    .filter_map(Value::as_str)
                    .take(16)
                    .map(|f| f.chars().take(128).collect())
                    .collect()
            })
            .unwrap_or_default()),
        Some("refused") => Err(format!(
            "it refused to list: {}",
            answer
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .filter(|c| !c.is_control())
                .take(64)
                .collect::<String>()
        )),
        other => Err(format!(
            "the relay's answer is {:?}, not `listed`",
            other.map(|t| t.chars().take(32).collect::<String>())
        )),
    }
}

/// Accepts any certificate of the relay, and checks the handshake's
/// signature with it: the Hub does not authenticate the relay (Q119). What
/// the relay cannot do for want of that is in the module's words.
#[derive(Debug)]
struct AnyRelay {
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for AnyRelay {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// The outer TLS 1.3 client configuration of the Hub toward the relay: its
/// member certificate, and any certificate of the relay accepted.
pub fn outer_client_config(
    cert: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
) -> Result<Arc<ClientConfig>, String> {
    let prov = provider();
    let cfg = ClientConfig::builder_with_provider(prov.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyRelay { provider: prov }))
        .with_client_auth_cert(vec![cert], key)
        .map_err(|e| e.to_string())?;
    Ok(Arc::new(cfg))
}

/// The name the outer handshake is made for: the relay is not named by
/// its certificate.
pub const OUTER_NAME: &str = "openseat-relay.invalid";

// ------------------------------------------------------------------ main

/// Whether the arguments ask for the relay: only the first word chooses
/// that mode, as for `--copy-launcher` and `--maintain`.
pub fn is_relay_request(words: &[std::ffi::OsString]) -> bool {
    words.first().is_some_and(|w| w == "relay")
}

/// The relay's command line, as `run` takes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Args {
    pub dir: PathBuf,
    pub listen: SocketAddr,
    pub agent_port: u16,
    pub max_pending: usize,
    pub max_pending_per_source: usize,
}

/// Reads `relay --config-dir <dir> [--listen <address:port>]
/// [--agent-port <port>] [--max-pending <n>] [--max-pending-per-source <n>]`.
/// A value is the next word or follows an `=` in the same word
/// (`--listen=0.0.0.0:7444`, as the chart renders it).
pub fn parse_args(words: &[std::ffi::OsString]) -> Result<Args, String> {
    let mut dir: Option<PathBuf> = None;
    let mut listen = SocketAddr::from(([0, 0, 0, 0], RELAY_PORT));
    let mut agent_port = AGENT_PORT;
    let mut max_pending = DEFAULT_MAX_PENDING;
    let mut per_source = DEFAULT_MAX_PENDING_PER_SOURCE;
    let usage = "usage: openseat-agent relay --config-dir <dir> [--listen <address:port>] \
                 [--agent-port <port>] [--max-pending <n>] [--max-pending-per-source <n>]";
    let mut it = words.iter().skip(1).cloned();
    while let Some(w) = it.next() {
        let Some(text) = w.to_str() else {
            return Err(usage.to_owned());
        };
        let (flag, inline) = match text.split_once('=') {
            Some((f, v)) => (f, Some(v.to_owned())),
            None => (text, None),
        };
        let mut value = |what: &str| -> Result<String, String> {
            inline
                .clone()
                .or_else(|| it.next().and_then(|v| v.to_str().map(str::to_owned)))
                .ok_or_else(|| format!("{flag} takes {what}"))
        };
        match flag {
            "--config-dir" => dir = Some(PathBuf::from(value("a directory")?)),
            "--listen" => {
                listen = value("an address and a port")?
                    .parse()
                    .map_err(|_| "--listen takes an address and a port".to_owned())?;
            }
            "--agent-port" => {
                agent_port = value("a port")?
                    .parse()
                    .map_err(|_| "--agent-port takes a port".to_owned())?;
            }
            "--max-pending" => {
                max_pending = value("a number")?
                    .parse()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| "--max-pending takes a number above 0".to_owned())?;
            }
            "--max-pending-per-source" => {
                per_source = value("a number")?
                    .parse()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| "--max-pending-per-source takes a number above 0".to_owned())?;
            }
            _ => return Err(usage.to_owned()),
        }
    }
    let dir = dir.ok_or_else(|| "--config-dir is required".to_owned())?;
    Ok(Args {
        dir,
        listen,
        agent_port,
        max_pending,
        max_pending_per_source: per_source,
    })
}

/// `openseat-agent relay --config-dir <dir> [--listen <address>] [--agent-port <port>]`:
/// the relay's process. Runs until a signal. Returns the exit status.
pub async fn run(words: &[std::ffi::OsString]) -> u8 {
    let args = match parse_args(words) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("openseat-relay: {e}");
            return 2;
        }
    };
    let (dir, listen, port) = (args.dir, args.listen, args.agent_port);
    let mut cfg = match RelayConfig::from_dir(&dir, listen, port) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("openseat-relay: cannot start: {e}");
            return 1;
        }
    };
    cfg.max_preauth = args.max_pending;
    cfg.max_preauth_per_ip = args.max_pending_per_source;
    let relay = match start(cfg).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("openseat-relay: cannot start: {e}");
            return 1;
        }
    };
    eprintln!(
        "openseat-relay: listening on {} for {} authorities",
        relay.local_addr(),
        relay.authorities().len()
    );
    let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("openseat-relay: cannot watch for signals: {e}");
            return 1;
        }
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
        _ = relay.wait() => {}
    }
    relay.stop().await;
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranges() -> Ranges {
        Ranges {
            pods: parse_ranges("10.42.0.0/16\n2001:db8:42::/48\n").unwrap(),
            services: parse_ranges("10.42.200.0/24\n").unwrap(),
            nodes: parse_ranges("10.42.1.0/24\n").unwrap(),
        }
    }

    fn refused(to: &str) -> &'static str {
        check_target(to, 7443, &ranges()).unwrap_err().0
    }

    /// [6.4-E] C87: an address of a pod range, on the agent's port, is the
    /// only thing the relay opens.
    #[test]
    fn the_relay_opens_a_pod_address_on_the_agents_port() {
        assert_eq!(
            check_target("10.42.3.4:7443", 7443, &ranges()).unwrap(),
            "10.42.3.4:7443".parse().unwrap()
        );
        assert_eq!(
            check_target("[2001:db8:42::9]:7443", 7443, &ranges()).unwrap(),
            "[2001:db8:42::9]:7443".parse().unwrap()
        );
    }

    /// [6.4-E] C87: no name is resolved, and nothing that is not an
    /// address and a port is taken.
    #[test]
    fn the_relay_refuses_a_name_and_text_that_is_not_an_address() {
        for to in [
            "pod.example.com:7443",
            "localhost:7443",
            "10.42.3.4",
            "10.42.3.4:",
            ":7443",
            "10.42.3.4:7443 ",
            "http://10.42.3.4:7443",
            "10.42.3.4:70000",
            "10.42.3.4:7443/x",
            "",
            "[fe80::1%eth0]:7443",
        ] {
            assert_eq!(refused(to), code::BAD_TARGET, "{to:?}");
        }
    }

    /// [6.4-E] C87: another port than the agent's is refused, in every
    /// range.
    #[test]
    fn the_relay_refuses_another_port() {
        for to in [
            "10.42.3.4:22",
            "10.42.3.4:7444",
            "10.42.3.4:443",
            "10.42.3.4:0",
        ] {
            assert_eq!(refused(to), code::PORT, "{to}");
        }
    }

    /// [6.4-E] C87: loopback, link-local, unspecified, multicast and
    /// broadcast are never opened, in either version and in the
    /// IPv4-mapped form, even where a pod range holds them.
    #[test]
    fn the_relay_refuses_loopback_link_local_unspecified_and_multicast() {
        // A pod range that holds them all: the class is refused first.
        let wide = Ranges {
            pods: parse_ranges("127.0.0.0/8\n169.254.0.0/16\n0.0.0.0/8\n224.0.0.0/4\n::/8\nfe80::/10\nff00::/8\n240.0.0.0/4\n").unwrap(),
            services: parse_ranges("10.43.0.0/16\n").unwrap(),
            nodes: parse_ranges("10.0.0.0/24\n").unwrap(),
        };
        for to in [
            "127.0.0.1:7443",
            "127.255.255.254:7443",
            "169.254.169.254:7443",
            "0.0.0.0:7443",
            "224.0.0.1:7443",
            "239.1.2.3:7443",
            "255.255.255.255:7443",
            "[::1]:7443",
            "[::]:7443",
            "[fe80::1]:7443",
            "[febf::1]:7443",
            "[ff02::1]:7443",
            "[::ffff:127.0.0.1]:7443",
            "[::ffff:169.254.169.254]:7443",
        ] {
            assert_eq!(
                check_target(to, 7443, &wide).unwrap_err().0,
                code::ADDRESS_CLASS,
                "{to}"
            );
        }
    }

    /// [6.4-E] C87: the service and node ranges are never opened, even
    /// where they overlap a pod range.
    #[test]
    fn the_relay_refuses_service_and_node_addresses_inside_a_pod_range() {
        assert_eq!(refused("10.42.200.10:7443"), code::SERVICE_OR_NODE);
        assert_eq!(refused("10.42.1.7:7443"), code::SERVICE_OR_NODE);
        // The edges of a range are in it.
        assert_eq!(refused("10.42.200.0:7443"), code::SERVICE_OR_NODE);
        assert_eq!(refused("10.42.200.255:7443"), code::SERVICE_OR_NODE);
        // An IPv4-mapped form is judged as the IPv4 address it carries.
        assert_eq!(refused("[::ffff:10.42.200.10]:7443"), code::SERVICE_OR_NODE);
        // Beside them, the pod range is open.
        assert!(check_target("10.42.2.7:7443", 7443, &ranges()).is_ok());
        assert!(check_target("10.42.201.1:7443", 7443, &ranges()).is_ok());
    }

    /// [6.4-E] C87: an address in no pod range is refused, which is what a
    /// service address of the API and a public address are.
    #[test]
    fn the_relay_refuses_an_address_outside_the_pod_ranges() {
        for to in [
            "10.43.0.1:7443",
            "192.0.2.10:7443",
            "198.51.100.7:7443",
            "10.41.255.255:7443",
            "10.43.0.0:7443",
            "[2001:db8:43::1]:7443",
            "[2001:db8::1]:7443",
        ] {
            assert_eq!(refused(to), code::OUTSIDE_PODS, "{to}");
        }
    }

    /// [6.4-E] A range is an address or a network with its prefix length,
    /// as the chart takes it, and nothing else.
    #[test]
    fn ranges_are_read_as_the_chart_reads_them() {
        assert_eq!(
            Cidr::parse("192.0.2.20").unwrap().to_string(),
            "192.0.2.20/32"
        );
        assert_eq!(
            Cidr::parse("2001:db8::20").unwrap().to_string(),
            "2001:db8::20/128"
        );
        assert_eq!(
            Cidr::parse("198.51.100.0/28").unwrap().to_string(),
            "198.51.100.0/28"
        );
        for bad in [
            "",
            "10.0.0.0/0",
            "::/0",
            "10.0.0.1/24",
            "10.0.0.0/33",
            "10.0.0.0/024",
            "10.0.0.0/",
            "010.0.0.0/8",
            "::ffff:10.0.0.1",
            "::ffff:10.0.0.0/104",
            "10.0.0.0/8/8",
            "pods",
            "2001:db8::1/129",
            "2001:db8::1/64",
        ] {
            assert!(Cidr::parse(bad).is_err(), "{bad:?} is refused");
        }
        let mut list = parse_ranges("# the pods\n10.42.0.0/16\n\n  2001:db8::/32  \n").unwrap();
        assert_eq!(list.len(), 2);
        assert!(list.remove(0).contains("10.42.9.9".parse().unwrap()));
        assert!(!list[0].contains("10.42.9.9".parse().unwrap()));
        assert!(parse_ranges("10.42.0.0/16\nnot-a-range\n").is_err());
    }

    /// [6.4-E] The certificates of a PEM text are split, each as its own
    /// text, and what is not a certificate is dropped.
    #[test]
    fn a_pem_text_is_split_into_its_certificates() {
        let one = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        let two = "-----BEGIN CERTIFICATE-----\nBBBB\n-----END CERTIFICATE-----\n";
        let parts = split_pem(&format!(
            "{one}\n{two}-----BEGIN PRIVATE KEY-----\nxx\n-----END PRIVATE KEY-----\n"
        ));
        assert_eq!(parts, vec![one.to_owned(), two.to_owned()]);
        assert!(split_pem("nothing").is_empty());
    }

    /// [6.4-E] What the log holds of an instance's id is bounded and has no
    /// character that ends a line or starts another field.
    #[test]
    fn the_log_holds_nothing_that_breaks_its_line() {
        assert_eq!(log_safe("abc-1.2:3_x"), "abc-1.2:3_x");
        assert_eq!(log_safe("a b\nc=d\"e"), "a?b?c?d?e");
        assert_eq!(log_safe(&"x".repeat(200)).len(), 64);
    }
}
