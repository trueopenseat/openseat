//! The Hub's side of one connection to an agent (§4 "Messages"; C32, C51,
//! C52, C65): TCP with keep-alive, TLS 1.3 with the Hub's certificate, the
//! agent's certificate judged against what the Hub expects of it, yamux,
//! and the control stream with its `hello` and `report`.
//!
//! The Hub writes `hello` first on the control stream and opens no other
//! stream before the `report` (C65 (2)); a connection counts as accepted
//! only when the agent has answered (C52).

use super::authority::HubIdentity;
use crate::backend::{BoxStream, boxed};
use openseat_agent::mux::{self, Control, MuxStream};
use openseat_agent::pki::{
    URI_INSTANCE, ValueName, binding_holds, cert_info, fingerprint, provider, same_value,
    value_name,
};
use openseat_agent::proto::{self, ProtoError};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::{Mutex as AsyncMutex, broadcast, mpsc, oneshot};
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;
use yamux::Mode;

/// A message of the agent, or a request of the Hub.
pub type Msg = Map<String, Value>;

/// What a connection is made with.
#[derive(Clone, Debug)]
pub struct LinkParams {
    pub addr: SocketAddr,
    pub identity: Arc<HubIdentity>,
    pub instance: String,
    /// The one-time value the agent's certificate must be bound to (C86):
    /// given until the fingerprint is recorded. The certificate carries
    /// the binding of this value to its own key, never the value; the
    /// Hub has the value from its own record of the pod and checks the
    /// binding against the key presented ([`openseat_agent::pki::binding`]).
    pub nonce: Option<String>,
    /// Whether an agent built before 6.4-C, whose certificate carries the
    /// value itself and no binding, is accepted (C86): only by a Hub
    /// inside the cluster, for a pod made before the binding. `false`
    /// refuses it in the certificate check with [`LinkError::Unbound`],
    /// before anything is sent.
    pub accept_unbound: bool,
    /// The fingerprint recorded at first contact; the only certificate
    /// accepted after it (§4).
    pub pin: Option<String>,
    pub epoch: u64,
    pub connect_timeout: Duration,
    /// The wait for the agent's answer to `hello`.
    pub hello_timeout: Duration,
    /// The types of stream the agent may open on this connection (`proxy`
    /// for a build, `hub_socket` for an instance): what the pod's kind uses.
    /// A stream of any other type is refused (§4 "Messages").
    pub stream_types: Vec<String>,
    /// The gate of `hub.lock` (C89): the `hello` of a connection, which
    /// raises the agent's highest epoch, and every request that changes
    /// something in the pod ([`changes_the_pod`]) begin only while it is
    /// open, and it is asked again right before they are written. `None`
    /// in a command, which holds no lock.
    pub fence: Option<openseat_types::fence::Fence>,
    /// The relay the connection goes through (`agent_route = "relay"`,
    /// C87): the Hub connects to it, completes the outer handshake, asks it
    /// to open `addr`, and runs the handshake with the agent over the
    /// same bytes. `None`: the connection goes to `addr` itself. The
    /// agent's certificate, its pin and its epoch are judged the same
    /// either way.
    pub via: Option<super::relay::RelayRoute>,
}

/// Whether a request of the Hub changes something in the agent's pod: the
/// environment handed over, a stop, the trust given or taken back, a run's
/// finishing. These wait for the gate of `hub.lock` (C89).
pub fn changes_the_pod(kind: Option<&str>) -> bool {
    matches!(
        kind,
        Some("env" | "stop" | "trust_add" | "trust_drop" | "finish")
    )
}

impl LinkParams {
    pub fn new(
        addr: SocketAddr,
        identity: Arc<HubIdentity>,
        instance: &str,
        epoch: u64,
    ) -> LinkParams {
        LinkParams {
            addr,
            identity,
            instance: instance.to_owned(),
            nonce: None,
            accept_unbound: false,
            pin: None,
            epoch,
            connect_timeout: Duration::from_secs(5),
            hello_timeout: Duration::from_secs(15),
            stream_types: Vec::new(),
            fence: None,
            via: None,
        }
    }
}

/// Why a connection was not made, or ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkError {
    /// The address does not answer.
    Unreachable(String),
    /// The agent refused the connection after the handshake: an alert or an
    /// end of stream where the answer to `hello` was due (C52).
    Refused(String),
    /// The agent answered `hello` with an error, `agent.epoch_lower` among
    /// them; with that one, the highest epoch the agent has seen, when it
    /// says so.
    Agent {
        code: String,
        message: String,
        highest_epoch: Option<u64>,
    },
    /// The certificate the agent showed is not the one expected: another
    /// instance, another one-time value, or not the pinned fingerprint. A
    /// changed fingerprint is fatal (C65 (9)).
    Identity(String),
    /// The agent's certificate carries the one-time value and no binding:
    /// an agent built before 6.4-C, where the connection does not accept
    /// one (C86, `backend.agent_unbound`). Nothing was sent to it.
    Unbound(String),
    /// The agent spoke out of turn or out of the protocol.
    Protocol(String),
    /// The connection ended.
    Closed,
    /// No answer in time.
    Timeout,
    /// The gate of `hub.lock` is shut (C89): nothing was sent.
    Shut(String),
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LinkError::Unreachable(m) => write!(f, "the agent does not answer at its address: {m}"),
            LinkError::Refused(m) => write!(f, "refused by the agent: {m}"),
            LinkError::Agent { code, message, .. } => {
                write!(f, "the agent answered {code}: {message}")
            }
            LinkError::Identity(m) => write!(f, "the agent is not the one expected: {m}"),
            LinkError::Unbound(m) => write!(f, "the agent is older than this Hub allows: {m}"),
            LinkError::Protocol(m) => write!(f, "the agent broke the protocol: {m}"),
            LinkError::Closed => f.write_str("the connection to the agent ended"),
            LinkError::Timeout => f.write_str("the agent did not answer in time"),
            LinkError::Shut(m) => write!(f, "nothing was sent to the agent: {m}"),
        }
    }
}

impl std::error::Error for LinkError {}

#[derive(Debug)]
struct AgentVerifier {
    instance: String,
    nonce: Option<String>,
    accept_unbound: bool,
    pin: Option<String>,
    seen: Mutex<Option<String>>,
    rejected: Mutex<Option<LinkError>>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

/// What an older agent is told it lacks: the release that binds.
const UNBOUND: &str = "its certificate carries the one-time value and no binding: an agent \
                       built before 6.4-C; set an `agent_image` of 6.4-C or later";

impl AgentVerifier {
    /// Refuses the certificate. `why` names what was wrong and never a
    /// value: neither the one-time value nor a binding is in it.
    fn reject(&self, why: &str) -> Result<ServerCertVerified, rustls::Error> {
        self.refuse(LinkError::Identity(why.to_owned()))
    }

    fn refuse(&self, e: LinkError) -> Result<ServerCertVerified, rustls::Error> {
        let text = e.to_string();
        *self.rejected.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
        Err(rustls::Error::General(text))
    }
}

impl ServerCertVerifier for AgentVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let info = match cert_info(end_entity.as_ref()) {
            Ok(i) => i,
            Err(e) => return self.reject(&format!("the certificate cannot be read: {e}")),
        };
        if info.one(URI_INSTANCE) != Some(self.instance.as_str()) {
            return self.reject("the certificate names another instance");
        }
        let fp = fingerprint(end_entity.as_ref());
        if let Some(p) = &self.pin
            && *p != fp
        {
            return self.reject("the certificate is not the pinned one");
        }
        // C86. An older agent is recognised here, before anything is
        // sent, also when its fingerprint is pinned: one that may not be
        // accepted is refused whatever else it shows.
        match value_name(&info) {
            ValueName::Older(_) if !self.accept_unbound => {
                return self.refuse(LinkError::Unbound(UNBOUND.to_owned()));
            }
            ValueName::Ambiguous => {
                return self.reject("the certificate names its one-time value more than once");
            }
            _ => {}
        }
        // At first contact: the binding of the value to the key presented,
        // compared in constant time. A party on the path sees only the
        // binding of the real agent's key, and cannot make one for its own
        // key without the value.
        if let Some(n) = &self.nonce {
            let holds = match value_name(&info) {
                ValueName::Binding(b) => binding_holds(n, &self.instance, &info.spki, b),
                ValueName::Older(v) => same_value(n, v),
                ValueName::Missing | ValueName::Ambiguous => false,
            };
            if !holds {
                return self.reject("the certificate does not bind the one-time value to its key");
            }
        }
        *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(fp);
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            m,
            c,
            d,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            m,
            c,
            d,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// A relayed stream to the application, counted while it is open so that a
/// connection that is being replaced is closed when its last one ends
/// (C51).
pub struct Relay {
    inner: MuxStream,
    /// The count of exchanges this one is part of; `None` for a stream the
    /// agent opened, which the multiplexer counts itself.
    open: Option<Arc<AtomicUsize>>,
}

impl std::fmt::Debug for Relay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Relay")
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        if let Some(open) = &self.open {
            open.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl AsyncRead for Relay {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Relay {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct Shared {
    control: Control,
    wr: AsyncMutex<WriteHalf<MuxStream>>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Msg>>>,
    next_id: AtomicU64,
    /// The agent's own messages since the connection was accepted (the
    /// last [`EVENT_BACKLOG`] of them) and the channel later ones are sent
    /// on: a subscriber takes both under one lock, so that a message sent
    /// right after the `report` is not lost to one that subscribes later.
    events: Mutex<EventLog>,
    token: CancellationToken,
    /// Relayed streams open or being opened.
    open: Arc<AtomicUsize>,
    /// Requests that wait for their answer.
    asking: AtomicUsize,
    refused_streams: AtomicU64,
    incoming: IncomingSlot,
}

/// A stream the agent opened, of a type the connection takes: the type of
/// its header and the raw bytes after it.
pub struct Incoming {
    pub kind: String,
    pub stream: BoxStream,
}

impl std::fmt::Debug for Incoming {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Incoming")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// Where the streams of one connection wait for their taker.
struct SlotState {
    /// The queue's receiving end while no taker holds it.
    rx: Option<mpsc::Receiver<Incoming>>,
    /// Set while the streams were let go by their taker and not taken
    /// again: a stream that comes then is refused, not kept for nobody.
    /// Under the one lock with `rx`, so that a stream is either queued
    /// before a taker lets go (and closed with what waits) or refused.
    released: bool,
}

#[derive(Clone)]
struct IncomingSlot {
    state: Arc<Mutex<SlotState>>,
    tx: mpsc::Sender<Incoming>,
    /// The connection's: once it is cancelled, no stream comes any more.
    closed: CancellationToken,
}

impl IncomingSlot {
    fn new(capacity: usize, closed: CancellationToken) -> IncomingSlot {
        let (tx, rx) = mpsc::channel(capacity);
        IncomingSlot {
            state: Arc::new(Mutex::new(SlotState {
                rx: Some(rx),
                released: false,
            })),
            tx,
            closed,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SlotState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn take(&self) -> Option<IncomingStreams> {
        let mut state = self.lock();
        let rx = state.rx.take()?;
        state.released = false;
        Some(IncomingStreams {
            rx: Some(rx),
            slot: self.clone(),
        })
    }

    /// Queues a stream for the taker, or says why it is refused.
    fn offer(&self, incoming: Incoming) -> Result<(), &'static str> {
        self.offer_between(incoming, || {})
    }

    /// [`IncomingSlot::offer`], with `between` run after the stream was
    /// found wanted and before it is queued (for a test of that moment).
    fn offer_between(
        &self,
        incoming: Incoming,
        between: impl FnOnce(),
    ) -> Result<(), &'static str> {
        let state = self.lock();
        if state.released {
            return Err("nothing takes this connection's streams now");
        }
        between();
        let queued = self.tx.try_send(incoming);
        drop(state);
        queued.map_err(|_| "nothing takes this connection's streams")
    }
}

/// The streams of one connection, as one taker holds them: given back to
/// the connection when dropped.
pub struct IncomingStreams {
    rx: Option<mpsc::Receiver<Incoming>>,
    slot: IncomingSlot,
}

impl IncomingStreams {
    /// The next stream; `None` once the connection is closed.
    pub async fn recv(&mut self) -> Option<Incoming> {
        let rx = self.rx.as_mut()?;
        tokio::select! {
            biased;
            got = rx.recv() => got,
            _ = self.slot.closed.cancelled() => None,
        }
    }

    pub fn try_recv(&mut self) -> Result<Incoming, mpsc::error::TryRecvError> {
        use mpsc::error::TryRecvError;
        match self.rx.as_mut().map(|rx| rx.try_recv()) {
            Some(Err(TryRecvError::Empty)) if self.slot.closed.is_cancelled() => {
                Err(TryRecvError::Disconnected)
            }
            Some(got) => got,
            None => Err(TryRecvError::Disconnected),
        }
    }
}

impl Drop for IncomingStreams {
    fn drop(&mut self) {
        if let Some(mut rx) = self.rx.take() {
            let mut state = self.slot.lock();
            // Refused from now on, and what waits is closed: nobody serves
            // it until the streams are taken again.
            state.released = true;
            while rx.try_recv().is_ok() {}
            state.rx = Some(rx);
        }
    }
}

struct EventLog {
    seen: VecDeque<Msg>,
    tx: broadcast::Sender<Msg>,
}

/// The agent's own messages on one connection, from the first one after
/// its `report`.
pub struct Events {
    backlog: VecDeque<Msg>,
    rx: broadcast::Receiver<Msg>,
}

impl std::fmt::Debug for Events {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Events")
            .field("backlog", &self.backlog.len())
            .finish_non_exhaustive()
    }
}

impl Events {
    /// The next message; as a broadcast receiver's `recv`.
    pub async fn recv(&mut self) -> Result<Msg, broadcast::error::RecvError> {
        if let Some(m) = self.backlog.pop_front() {
            return Ok(m);
        }
        self.rx.recv().await
    }
}

/// How many of the agent's own messages a connection keeps for those that
/// subscribe later.
const EVENT_BACKLOG: usize = 64;

/// The most of an agent's text that is kept in a row, a status or a log
/// line.
pub const BRIEF: usize = 300;

/// Text of the agent, or made of it, as it is stored and logged: without
/// control characters and at most `max` bytes, cut at a character.
pub fn brief(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max));
    for c in text.chars() {
        let c = if c.is_control() { ' ' } else { c };
        if out.len() + c.len_utf8() > max {
            // Room for the mark that says it was cut.
            while out.len() + '…'.len_utf8() > max {
                out.pop();
            }
            out.push('…');
            break;
        }
        out.push(c);
    }
    out
}

/// How long the agent has to send a stream's header.
const HEADER_WAIT: Duration = Duration::from_secs(5);
/// How long the agent has to say whether it opened the application's
/// socket for a `relay` stream.
const RELAY_ACK_WAIT: Duration = Duration::from_secs(10);
/// Streams of the agent that wait to be taken; more are refused.
const INCOMING_QUEUE: usize = 64;
/// How many refused streams of one connection are written to the log.
const REFUSALS_LOGGED: u64 = 8;

/// One accepted connection to an agent.
pub struct AgentLink {
    shared: Arc<Shared>,
    report: Msg,
    fingerprint: String,
    epoch: u64,
    authority: String,
    addr: SocketAddr,
    born: Instant,
    renew_at: SystemTime,
    not_after: SystemTime,
    fence: Option<openseat_types::fence::Fence>,
}

impl std::fmt::Debug for AgentLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentLink")
            .field("addr", &self.addr)
            .field("epoch", &self.epoch)
            .field("authority", &self.authority)
            .finish_non_exhaustive()
    }
}

/// A length and one JSON object, as the agent reads it; unlike
/// `proto::write_msg` it may be as large as an `env` message.
async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, v: &Value, max: usize) -> io::Result<()> {
    let mut body = serde_json::to_vec(v).map_err(io::Error::other)?;
    if body.len() > max {
        // The size is read before the bytes are cleared.
        let size = body.len();
        zeroize::Zeroize::zeroize(&mut body);
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("a message of {size} bytes is above the limit of {max}"),
        ));
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    zeroize::Zeroize::zeroize(&mut body);
    let r = async {
        w.write_all(&out).await?;
        w.flush().await
    }
    .await;
    zeroize::Zeroize::zeroize(&mut out);
    r
}

fn u64_of(m: &Msg, k: &str) -> Option<u64> {
    m.get(k).and_then(Value::as_u64)
}

impl AgentLink {
    /// Connects, completes the handshake and gets the agent's answer to
    /// `hello`. Only then is the connection accepted (C52).
    pub async fn connect(p: LinkParams) -> Result<AgentLink, LinkError> {
        let prov = provider();
        let verifier = Arc::new(AgentVerifier {
            instance: p.instance.clone(),
            nonce: p.nonce.clone(),
            accept_unbound: p.accept_unbound,
            pin: p.pin.clone(),
            seen: Mutex::new(None),
            rejected: Mutex::new(None),
            provider: prov.clone(),
        });
        let cfg = ClientConfig::builder_with_provider(prov)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|e| LinkError::Protocol(e.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(verifier.clone())
            .with_client_auth_cert(vec![p.identity.cert.clone()], p.identity.private_key())
            .map_err(|e| LinkError::Protocol(e.to_string()))?;
        let rejected =
            |v: &AgentVerifier| v.rejected.lock().unwrap_or_else(|e| e.into_inner()).clone();

        // C89: a connection's `hello` raises the agent's highest epoch, a
        // change; it begins only while `hub.lock` is confirmed.
        if let Some(Err(shut)) = p.fence.as_ref().map(|f| f.check()) {
            return Err(LinkError::Shut(shut.to_string()));
        }
        let tcp = match &p.via {
            None => {
                let tcp = match tokio::time::timeout(p.connect_timeout, TcpStream::connect(p.addr))
                    .await
                {
                    Ok(Ok(t)) => t,
                    Ok(Err(e)) => return Err(LinkError::Unreachable(e.to_string())),
                    Err(_) => {
                        return Err(LinkError::Unreachable("no answer to the connection".into()));
                    }
                };
                let _ = tcp.set_nodelay(true);
                let _ = mux::keep_alive(&tcp);
                super::relay::Channel::Direct(tcp)
            }
            // C87: one connection to the relay for this link, which names
            // the pod's address; what follows is the agent's TLS.
            Some(route) => {
                // At most `RELAY_DIALS` connections to the relay are being
                // opened at once from this process: a mass reconnect (the
                // relay restarted, the Hub's network back) queues here and
                // does not storm the relay.
                // The wait for a turn is bounded by `connect_timeout`, so
                // links behind dead pods' dials do not queue without end,
                // and the gate of hub.lock (C104) is asked again once the
                // turn is had, since the wait may have outlasted it.
                let Ok(_turn) =
                    tokio::time::timeout(p.connect_timeout, super::relay::dial_turn()).await
                else {
                    return Err(LinkError::Timeout);
                };
                if let Some(Err(shut)) = p.fence.as_ref().map(|f| f.check()) {
                    return Err(LinkError::Shut(shut.to_string()));
                }
                match super::relay::open_through(
                    route,
                    &p.identity,
                    p.addr,
                    &p.instance,
                    p.connect_timeout,
                )
                .await
                {
                    Ok((channel, _authorities)) => channel,
                    Err(super::relay::RelayFault::Timeout) => return Err(LinkError::Timeout),
                    Err(fault) => return Err(LinkError::Unreachable(fault.to_string())),
                }
            }
        };
        let name = ServerName::try_from("openseat-agent.invalid")
            .map_err(|e| LinkError::Protocol(e.to_string()))?;
        let handshake = TlsConnector::from(Arc::new(cfg)).connect(name, tcp);
        let tls = match tokio::time::timeout(p.hello_timeout, handshake).await {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => {
                return Err(match rejected(&verifier) {
                    Some(why) => why,
                    None => LinkError::Refused(e.to_string()),
                });
            }
            Err(_) => return Err(LinkError::Timeout),
        };

        let token = CancellationToken::new();
        let mux::Mux {
            control,
            mut inbound,
            task: _,
        } = mux::spawn(tls, Mode::Client, token.clone());
        let guard = token.clone().drop_guard();
        let ctl = control
            .open_stream()
            .await
            .map_err(|e| LinkError::Refused(e.to_string()))?;
        let (mut rd, mut wr) = tokio::io::split(ctl);
        // `hello` first, with an id of 1. `hub_boot_ms` is the Hub's clock
        // from boot, from which the agent times the confirmations of a
        // moving deadline (C36).
        let hello = json!({
            "type": "hello", "id": 1, "version": proto::VERSION, "instance": p.instance,
            "epoch": p.epoch, "member_id": p.identity.member, "hub_time_ms": unix_ms(),
            "hub_boot_ms": openseat_agent::deadline::boot_ms(),
        });
        // Asked again right before it is written: the connection took time.
        if let Some(Err(shut)) = p.fence.as_ref().map(|f| f.check()) {
            return Err(LinkError::Shut(shut.to_string()));
        }
        write_frame(&mut wr, &hello, proto::MAX_FRAME)
            .await
            .map_err(|e| LinkError::Refused(e.to_string()))?;
        let answer = tokio::time::timeout(p.hello_timeout, proto::read_msg(&mut rd)).await;
        let report = match answer {
            Err(_) => return Err(LinkError::Timeout),
            Ok(Err(ProtoError::Eof)) => {
                return Err(match rejected(&verifier) {
                    Some(why) => why,
                    None => LinkError::Refused("the agent closed the connection".into()),
                });
            }
            Ok(Err(ProtoError::Io(e))) => return Err(LinkError::Refused(e.to_string())),
            Ok(Err(e)) => return Err(LinkError::Protocol(e.to_string())),
            Ok(Ok(m)) => m,
        };
        match report.get("type").and_then(Value::as_str) {
            Some("report") => {}
            Some("error") => {
                // The agent's own words, cut to what a line holds.
                return Err(LinkError::Agent {
                    code: brief(report.get("code").and_then(Value::as_str).unwrap_or(""), 64),
                    message: brief(error_message(&report), BRIEF),
                    highest_epoch: u64_of(&report, "highest_epoch"),
                });
            }
            other => {
                return Err(LinkError::Protocol(format!(
                    "the answer to `hello` is {:?}, not `report`",
                    other.map(|t| brief(t, 64))
                )));
            }
        }
        if u64_of(&report, "version") != Some(proto::VERSION)
            || report.get("instance").and_then(Value::as_str) != Some(p.instance.as_str())
        {
            return Err(LinkError::Protocol(
                "the report names another version or instance".into(),
            ));
        }
        let fp = verifier
            .seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| LinkError::Protocol("no certificate was seen".into()))?;

        // A stream the agent opened before its answer was read is refused:
        // dropped, which resets it (§4 "Messages").
        let mut early = 0u64;
        while inbound.try_recv().is_ok() {
            early += 1;
        }
        // Made before the reader starts: nothing the agent sends after its
        // `report` is lost, whenever its readers subscribe.
        let (events, _) = broadcast::channel(EVENT_BACKLOG);
        let shared = Arc::new(Shared {
            control,
            wr: AsyncMutex::new(wr),
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(2),
            events: Mutex::new(EventLog {
                seen: VecDeque::new(),
                tx: events,
            }),
            token: token.clone(),
            open: Arc::new(AtomicUsize::new(0)),
            asking: AtomicUsize::new(0),
            refused_streams: AtomicU64::new(early),
            incoming: IncomingSlot::new(INCOMING_QUEUE, token.clone()),
        });
        // The agent's own streams: one header frame names the type. A type
        // the instance's kind does not use is refused, and so is a stream
        // nobody takes; neither ends the connection.
        {
            let shared = shared.clone();
            let types = p.stream_types.clone();
            let instance = p.instance.clone();
            tokio::spawn(async move {
                loop {
                    let s = tokio::select! {
                        _ = shared.token.cancelled() => break,
                        s = inbound.recv() => s,
                    };
                    let Some(mut s) = s else {
                        // The multiplexer ended: so does the connection, and
                        // with it every taker's wait for a stream.
                        shared.token.cancel();
                        break;
                    };
                    let (shared, types) = (shared.clone(), types.clone());
                    let instance = instance.clone();
                    tokio::spawn(async move {
                        let header = tokio::time::timeout(HEADER_WAIT, proto::read_msg(&mut s));
                        let kind = match header.await {
                            Ok(Ok(h)) => h.get("type").and_then(Value::as_str).map(str::to_owned),
                            _ => None,
                        };
                        // A refused stream is a connection of a build that
                        // ends with nothing said: why is in the Hub's log.
                        let why = match kind {
                            None => Some("it did not name its type in time".to_owned()),
                            Some(kind) if !types.contains(&kind) => Some(format!(
                                "streams of the type `{}` are not taken from this pod",
                                brief(&kind, 32)
                            )),
                            Some(kind) => shared
                                .incoming
                                .offer(Incoming {
                                    kind,
                                    stream: boxed(Relay {
                                        inner: s,
                                        open: None,
                                    }),
                                })
                                .err()
                                .map(str::to_owned),
                        };
                        if let Some(why) = why {
                            let refused = shared.refused_streams.fetch_add(1, Ordering::Relaxed);
                            if refused < REFUSALS_LOGGED {
                                tracing::warn!(
                                    instance = %instance,
                                    "a stream the agent opened was refused: {why}"
                                );
                            }
                        }
                    });
                }
            });
        }
        // The reader: a task, since a read is not cancel-safe.
        {
            let shared = shared.clone();
            tokio::spawn(async move {
                loop {
                    let m = tokio::select! {
                        _ = shared.token.cancelled() => break,
                        m = proto::read_msg(&mut rd) => m,
                    };
                    let Ok(m) = m else { break };
                    match u64_of(&m, "re") {
                        Some(re) => {
                            let waiter = shared
                                .pending
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&re);
                            if let Some(w) = waiter {
                                let _ = w.send(m);
                            }
                        }
                        None => {
                            let mut log = shared.events.lock().unwrap_or_else(|e| e.into_inner());
                            if log.seen.len() == EVENT_BACKLOG {
                                log.seen.pop_front();
                            }
                            log.seen.push_back(m.clone());
                            let _ = log.tx.send(m);
                        }
                    }
                }
                shared.token.cancel();
                shared
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
            });
        }
        std::mem::forget(guard);
        let id = &p.identity;
        Ok(AgentLink {
            shared,
            report,
            fingerprint: fp,
            epoch: p.epoch,
            authority: id.authority.clone(),
            addr: p.addr,
            born: Instant::now(),
            renew_at: id.renew_at(),
            not_after: id.not_after,
            fence: p.fence.clone(),
        })
    }

    /// The agent's `report` (§4).
    pub fn report(&self) -> &Msg {
        &self.report
    }

    /// The fingerprint of the agent's certificate, as seen at the
    /// handshake.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The fingerprint of the authority that issued this connection's Hub
    /// certificate.
    pub fn authority(&self) -> &str {
        &self.authority
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn born(&self) -> Instant {
        self.born
    }

    /// When the connection is renewed: two thirds of its certificate's life
    /// (C51).
    pub fn renew_at(&self) -> SystemTime {
        self.renew_at
    }

    /// When the agent closes the connection (C51).
    pub fn not_after(&self) -> SystemTime {
        self.not_after
    }

    pub fn is_closed(&self) -> bool {
        self.shared.token.is_cancelled()
    }

    /// Resolves when the connection has ended.
    pub async fn closed(&self) {
        self.shared.token.cancelled().await;
    }

    /// Relayed streams open now, those being opened among them.
    pub fn open_streams(&self) -> usize {
        self.shared.open.load(Ordering::Relaxed)
    }

    /// Everything that is under way on the connection: relayed streams,
    /// streams being opened, and requests that wait for their answer. A
    /// connection that is being replaced closes when this is nothing
    /// (C51).
    pub fn busy(&self) -> usize {
        self.open_streams() + self.shared.asking.load(Ordering::Relaxed)
    }

    /// Streams of the agent that were refused: opened before its answer to
    /// `hello`, of a type this connection does not take, or not taken.
    pub fn refused_streams(&self) -> u64 {
        self.shared.refused_streams.load(Ordering::Relaxed)
    }

    /// The streams the agent opens, of the types the connection was made
    /// for. Given to one taker at a time: while it is held it is not given
    /// again, and once the taker drops it, it can be taken again on the
    /// same connection (a unit served again after it was let go). Streams
    /// wait for a taker in a bounded queue; when it is full, such a stream
    /// is refused.
    pub fn take_incoming(&self) -> Option<IncomingStreams> {
        self.shared.incoming.take()
    }

    /// Closes the connection and every stream on it.
    pub fn close(&self) {
        self.shared.token.cancel();
    }

    /// The agent's own messages: `started`, `exec_failed`, `ended`,
    /// `listener`, `signal_refused` (§4). Every subscriber is given them
    /// from the first one after the `report`, whenever it subscribes (the
    /// last 64 of them, for one that comes late).
    pub fn events(&self) -> Events {
        let log = self.shared.events.lock().unwrap_or_else(|e| e.into_inner());
        Events {
            backlog: log.seen.clone(),
            rx: log.tx.subscribe(),
        }
    }

    /// Sends a request and waits for what answers it (`re`). An `error`
    /// answer is returned as it is: see [`error_code`].
    pub async fn request(&self, mut msg: Value, within: Duration) -> Result<Msg, LinkError> {
        if self.is_closed() {
            return Err(LinkError::Closed);
        }
        // Counted from before it is written to after it is answered: a
        // connection that is being replaced is not closed under it.
        let _asking = Counted::new(&self.shared.asking);
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        msg["id"] = json!(id);
        let (tx, rx) = oneshot::channel();
        self.shared
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        let max = if msg.get("type").and_then(Value::as_str) == Some("env") {
            proto::MAX_ENV_FRAME
        } else {
            proto::MAX_FRAME
        };
        let changes = changes_the_pod(msg.get("type").and_then(Value::as_str));
        let sent = {
            let mut wr = self.shared.wr.lock().await;
            // C89: a request that changes something in the pod is asked of
            // the gate right before its bytes are written, after the wait
            // for the connection and for the writer.
            if changes && let Some(Err(shut)) = self.fence.as_ref().map(|f| f.check()) {
                drop(wr);
                self.forget(id);
                return Err(LinkError::Shut(shut.to_string()));
            }
            write_frame(&mut *wr, &msg, max).await
        };
        if let Err(e) = sent {
            self.forget(id);
            if e.kind() == io::ErrorKind::InvalidInput {
                return Err(LinkError::Protocol(e.to_string()));
            }
            self.close();
            return Err(LinkError::Closed);
        }
        let answered = tokio::select! {
            _ = self.shared.token.cancelled() => Err(LinkError::Closed),
            r = tokio::time::timeout(within, rx) => match r {
                Ok(Ok(m)) => Ok(m),
                Ok(Err(_)) => Err(LinkError::Closed),
                Err(_) => Err(LinkError::Timeout),
            },
        };
        if answered.is_err() {
            self.forget(id);
        }
        answered
    }

    fn forget(&self, id: u64) {
        self.shared
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }

    /// Opens a `relay` stream to the application's socket.
    pub async fn open_relay(&self) -> io::Result<BoxStream> {
        if self.is_closed() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        // Counted before the stream is opened, not after its header is
        // written: a connection that is being replaced is not closed
        // between the two.
        let mut slot = Slot(Some(self.shared.open.clone()));
        self.shared.open.fetch_add(1, Ordering::Relaxed);
        let inner = self.shared.control.open_stream().await?;
        let mut relay = Relay {
            inner,
            open: slot.0.take(),
        };
        // From here the count is the relay's: dropping it gives it back.
        // An agent that says it does (`relay_ack` in its report) is asked
        // to answer before data flows: whether it opened the
        // application's socket. Without the answer a stream that ends at
        // once would be all the Hub sees of a socket that is not there,
        // or of a link in its place, which the agent does not follow.
        let ack = self.report.get("relay_ack").and_then(Value::as_bool) == Some(true);
        let header = if ack {
            json!({"type": "relay", "ack": true})
        } else {
            json!({"type": "relay"})
        };
        proto::write_msg(&mut relay.inner, &header)
            .await
            .map_err(|e| io::Error::other(e.to_string()))?;
        if ack {
            let answer =
                tokio::time::timeout(RELAY_ACK_WAIT, proto::read_msg(&mut relay.inner)).await;
            let answer = match answer {
                Ok(Ok(answer)) => answer,
                Ok(Err(e)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        format!("the agent did not say whether the stream was opened: {e}"),
                    ));
                }
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the agent did not say in time whether the stream was opened",
                    ));
                }
            };
            if answer.get("ok").and_then(Value::as_bool) != Some(true) {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    brief(error_message(&answer), BRIEF),
                ));
            }
        }
        Ok(boxed(relay))
    }
}

/// A place in the count of relayed streams, given back unless a relay
/// took it.
struct Slot(Option<Arc<AtomicUsize>>);

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(open) = &self.0 {
            open.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// One more in a count for as long as it lives.
struct Counted<'a>(&'a AtomicUsize);

impl<'a> Counted<'a> {
    fn new(count: &'a AtomicUsize) -> Counted<'a> {
        count.fetch_add(1, Ordering::Relaxed);
        Counted(count)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Drop for AgentLink {
    fn drop(&mut self) {
        // The link is held once (behind an `Arc`): when it goes, the
        // connection ends, and its tasks with it.
        self.shared.token.cancel();
    }
}

/// The `code` of an `error` answer.
pub fn error_code(m: &Msg) -> Option<&str> {
    (m.get("type").and_then(Value::as_str) == Some("error"))
        .then(|| m.get("code").and_then(Value::as_str))
        .flatten()
}

/// The message of an `error` answer.
pub fn error_message(m: &Msg) -> &str {
    m.get("message").and_then(Value::as_str).unwrap_or("")
}

pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// The wait after the `n`th refusal in a row (C52): 5 s, then double, up to
/// 5 minutes.
pub fn backoff(base: Duration, max: Duration, refusals: u32) -> Duration {
    let n = refusals.saturating_sub(1).min(16);
    base.saturating_mul(1u32 << n).min(max)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a_stream() -> Incoming {
        let (near, _far) = tokio::io::duplex(64);
        Incoming {
            kind: "hub_socket".to_owned(),
            stream: boxed(near),
        }
    }

    /// [6.2-B, second review L-3] A taker that lets go of the streams
    /// while a stream is being queued: the stream is closed with what
    /// waits, or refused; it is never left in the queue for a taker that
    /// comes later.
    #[test]
    fn a_stream_queued_as_its_taker_lets_go_is_not_left_for_the_next_taker() {
        let slot = IncomingSlot::new(4, CancellationToken::new());
        let taker = slot.take().expect("taken");
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let offered = slot.offer_between(a_stream(), move || {
            // The taker lets go in another thread, at this very moment.
            std::thread::spawn(move || {
                drop(taker);
                let _ = done_tx.send(());
            });
            // A letting go that waits for the stream to be queued does
            // not end here; one that does not wait ends quickly.
            let _ = done_rx.recv_timeout(Duration::from_millis(300));
        });
        // Whatever the letting go did, it ends.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut again = loop {
            if let Some(again) = slot.take() {
                break again;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the streams come back"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(
            again.try_recv().is_err(),
            "a stream offered as its taker let go was left for the next taker (offer: {offered:?})"
        );
    }

    /// Once let go, a stream is refused until the streams are taken again,
    /// and queued once they are.
    #[test]
    fn a_stream_after_the_taker_let_go_is_refused_and_queued_once_taken_again() {
        let slot = IncomingSlot::new(4, CancellationToken::new());
        assert!(slot.offer(a_stream()).is_ok(), "queued before any taker");
        drop(slot.take());
        assert!(slot.offer(a_stream()).is_err(), "refused once let go");
        let mut again = slot.take().expect("taken again");
        assert!(again.try_recv().is_err(), "what waited was closed");
        assert!(slot.offer(a_stream()).is_ok());
        assert!(again.try_recv().is_ok());
    }

    /// The taker's wait ends when the connection is closed, though the
    /// queue's sending end lives as long as the link does.
    #[tokio::test]
    async fn the_takers_wait_ends_when_the_connection_is_closed() {
        let closed = CancellationToken::new();
        let slot = IncomingSlot::new(4, closed.clone());
        let mut taker = slot.take().expect("taken");
        closed.cancel();
        let got = tokio::time::timeout(Duration::from_secs(5), taker.recv())
            .await
            .expect("the wait ends");
        assert!(got.is_none());
        assert!(matches!(
            taker.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
    }
}
