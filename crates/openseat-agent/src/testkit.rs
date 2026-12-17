//! The Hub's side, for tests (piece 6.1-A1; the Hub's client of 6.1-B uses
//! the same shapes).
//!
//! *   [`TestAuthority`] and [`HubCertSpec`]: an authority and the Hub
//!     certificates it issues, with the faults that the hostile-peer suite
//!     needs (no `clientAuth`, another installation, expired, ...).
//! *   [`Hub`]: a client with the agent's certificate pinned (or recorded at
//!     the first contact), TLS 1.3 only, yamux and the control stream.
//! *   [`first_read`]: what the agent sends after a TLS 1.3 handshake that
//!     it refuses: an alert or an end of stream, never a message (C52).

use crate::mux::{self, Control, MuxStream};
use crate::pki::{
    URI_INSTALLATION, URI_INSTANCE, URI_MEMBER, ValueName, binding_holds, cert_info, fingerprint,
    provider, value_name,
};
use crate::proto::{self, ProtoError};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose,
    Ia5String, IsCa, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, SanType,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use yamux::Mode;

/// A certificate authority the tests make: P-256, a CA.
pub struct TestAuthority {
    cert: rcgen::Certificate,
    key: KeyPair,
}

/// The key use a Hub certificate carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Eku {
    ClientAuth,
    /// An extension that lacks `clientAuth`.
    ServerAuthOnly,
    /// No extension.
    Absent,
}

/// What a Hub certificate is made with.
#[derive(Clone, Debug)]
pub struct HubCertSpec {
    pub member: String,
    pub installation: String,
    pub eku: Eku,
    /// Seconds from now to the start of validity (negative: in the past).
    pub valid_from_secs: i64,
    /// Seconds from now to the end of validity.
    pub valid_until_secs: i64,
    /// Further URI names.
    pub extra_uris: Vec<String>,
}

impl HubCertSpec {
    pub fn new(member: &str, installation: &str) -> HubCertSpec {
        HubCertSpec {
            member: member.to_owned(),
            installation: installation.to_owned(),
            eku: Eku::ClientAuth,
            valid_from_secs: -60,
            valid_until_secs: 24 * 3600,
            extra_uris: Vec::new(),
        }
    }
}

/// A Hub certificate and its key.
#[derive(Clone)]
pub struct HubIdentity {
    pub cert: CertificateDer<'static>,
    key: Vec<u8>,
    pub member: String,
}

impl HubIdentity {
    /// The certificate's key, for a TLS configuration of the tests'.
    pub fn private_key(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key.clone()))
    }
}

fn uri(s: &str) -> SanType {
    SanType::URI(Ia5String::try_from(s.to_owned()).expect("an IA5 string"))
}

fn dn(cn: &str) -> DistinguishedName {
    let mut d = DistinguishedName::new();
    d.push(DnType::CommonName, cn);
    d
}

impl TestAuthority {
    pub fn new(name: &str) -> TestAuthority {
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("a key");
        let mut p = CertificateParams::new(Vec::<String>::new()).expect("params");
        p.distinguished_name = dn(name);
        p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        p.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        let now = time::OffsetDateTime::now_utc();
        p.not_before = now - time::Duration::hours(1);
        p.not_after = now + time::Duration::days(365);
        let cert = p.self_signed(&key).expect("an authority");
        TestAuthority { cert, key }
    }

    /// The certificate as PEM: what an agent is started with.
    pub fn pem(&self) -> String {
        self.cert.pem()
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(self.cert.der().as_ref())
    }

    /// Issues a Hub certificate.
    pub fn issue(&self, spec: &HubCertSpec) -> HubIdentity {
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).expect("a key");
        let mut p = CertificateParams::new(Vec::<String>::new()).expect("params");
        p.distinguished_name = dn("openseat-hub");
        let mut names = vec![
            uri(&format!("{URI_MEMBER}{}", spec.member)),
            uri(&format!("{URI_INSTALLATION}{}", spec.installation)),
        ];
        names.extend(spec.extra_uris.iter().map(|u| uri(u)));
        p.subject_alt_names = names;
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = match spec.eku {
            Eku::ClientAuth => vec![ExtendedKeyUsagePurpose::ClientAuth],
            Eku::ServerAuthOnly => vec![ExtendedKeyUsagePurpose::ServerAuth],
            Eku::Absent => vec![],
        };
        let now = time::OffsetDateTime::now_utc();
        p.not_before = now + time::Duration::seconds(spec.valid_from_secs);
        p.not_after = now + time::Duration::seconds(spec.valid_until_secs);
        let cert = p
            .signed_by(&key, &self.cert, &self.key)
            .expect("a Hub certificate");
        HubIdentity {
            cert: cert.der().clone(),
            key: key.serialize_der(),
            member: spec.member.clone(),
        }
    }
}

/// How the client checks the agent's certificate.
#[derive(Clone, Debug, Default)]
pub struct Expect {
    pub instance: Option<String>,
    pub nonce: Option<String>,
    /// The pinned fingerprint; `None` records the first one seen.
    pub pin: Option<String>,
}

#[derive(Debug)]
struct AgentVerifier {
    expect: Expect,
    seen: Mutex<Option<String>>,
    provider: Arc<rustls::crypto::CryptoProvider>,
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
        let no = |m: &str| Err(rustls::Error::General(m.to_owned()));
        let info = cert_info(end_entity.as_ref()).map_err(rustls::Error::General)?;
        if let Some(i) = &self.expect.instance
            && info.one(URI_INSTANCE) != Some(i.as_str())
        {
            return no("the certificate names another instance");
        }
        // C86: the binding of the one-time value to the key presented.
        if let Some(n) = &self.expect.nonce {
            let instance = info.one(URI_INSTANCE).unwrap_or_default();
            match value_name(&info) {
                ValueName::Binding(b) if binding_holds(n, instance, &info.spki, b) => {}
                _ => return no("the certificate does not bind the one-time value to its key"),
            }
        }
        let fp = fingerprint(end_entity.as_ref());
        if let Some(p) = &self.expect.pin
            && *p != fp
        {
            return no("the certificate is not the pinned one");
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

/// The TLS versions the client offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Versions {
    Tls13,
    Tls12,
}

/// A TLS client configuration for the Hub's side. Returns it with the
/// place where the agent's fingerprint is recorded.
pub fn client_config(
    hub: Option<&HubIdentity>,
    expect: Expect,
    versions: Versions,
) -> (Arc<ClientConfig>, Arc<AgentSeen>) {
    let prov = provider();
    let verifier = Arc::new(AgentVerifier {
        expect,
        seen: Mutex::new(None),
        provider: prov.clone(),
    });
    let seen = Arc::new(AgentSeen(verifier.clone()));
    let v: &[&'static rustls::SupportedProtocolVersion] = match versions {
        Versions::Tls13 => &[&rustls::version::TLS13],
        Versions::Tls12 => &[&rustls::version::TLS12],
    };
    let b = ClientConfig::builder_with_provider(prov)
        .with_protocol_versions(v)
        .expect("versions")
        .dangerous()
        .with_custom_certificate_verifier(verifier);
    let cfg = match hub {
        Some(h) => b
            .with_client_auth_cert(
                vec![h.cert.clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(h.key.clone())),
            )
            .expect("a client certificate"),
        None => b.with_no_client_auth(),
    };
    (Arc::new(cfg), seen)
}

/// The fingerprint of the agent's certificate that the client saw.
pub struct AgentSeen(Arc<AgentVerifier>);

impl AgentSeen {
    pub fn fingerprint(&self) -> Option<String> {
        self.0
            .seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Connects and completes the TLS handshake. With TLS 1.3 the handshake
/// completes on the client's side before the agent has judged the client's
/// certificate (C52), so a refusal shows only at the first read.
pub async fn tls_connect(
    addr: SocketAddr,
    cfg: Arc<ClientConfig>,
) -> io::Result<TlsStream<TcpStream>> {
    let tcp = TcpStream::connect(addr).await?;
    let _ = mux::keep_alive(&tcp);
    let name = ServerName::try_from("openseat-agent.invalid").expect("a name");
    TlsConnector::from(cfg).connect(name, tcp).await
}

/// What the agent did after a handshake it does not accept.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A TLS alert (the text names it).
    Alert(String),
    /// The stream ended.
    Eof,
}

/// Reads from a TLS stream that the agent should have refused. It is an
/// alert or an end of stream; any byte the agent sends is a failure.
pub async fn first_read(mut s: TlsStream<TcpStream>, within: Duration) -> Result<Refusal, String> {
    let mut b = [0u8; 64];
    match tokio::time::timeout(within, s.read(&mut b)).await {
        Err(_) => Err("the agent neither answered nor closed".into()),
        Ok(Ok(0)) => Ok(Refusal::Eof),
        Ok(Ok(n)) => Err(format!("the agent sent {n} bytes")),
        Ok(Err(e)) => Ok(Refusal::Alert(e.to_string())),
    }
}

/// A message as a frame: length, then JSON.
pub fn frame(v: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(v).expect("JSON");
    let mut out = (body.len() as u32).to_be_bytes().to_vec();
    out.extend_from_slice(&body);
    out
}

/// A Hub's connection to an agent: yamux over TLS 1.3, with the control
/// stream open.
pub struct Hub {
    pub control: Control,
    /// Streams the agent opened (`proxy`).
    pub inbound: mpsc::UnboundedReceiver<MuxStream>,
    rd: ReadHalf<MuxStream>,
    wr: WriteHalf<MuxStream>,
    next_id: u64,
    backlog: VecDeque<Map<String, Value>>,
    pub seen: Arc<AgentSeen>,
    token: tokio_util::sync::CancellationToken,
    _session: tokio::task::JoinHandle<()>,
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

impl Hub {
    /// Connects as `hub` (or without a certificate), checking the agent's
    /// certificate as `expect` says.
    pub async fn connect(
        addr: SocketAddr,
        hub: Option<&HubIdentity>,
        expect: Expect,
    ) -> io::Result<Hub> {
        let (cfg, seen) = client_config(hub, expect, Versions::Tls13);
        let tls = tls_connect(addr, cfg).await?;
        Hub::over(tls, seen).await
    }

    /// As [`Hub::connect`], from the source address `from` (an address of
    /// the loopback network, such as 127.0.0.2).
    pub async fn connect_from(
        addr: SocketAddr,
        from: std::net::IpAddr,
        hub: Option<&HubIdentity>,
        expect: Expect,
    ) -> io::Result<Hub> {
        let (cfg, seen) = client_config(hub, expect, Versions::Tls13);
        let sock = tokio::net::TcpSocket::new_v4()?;
        sock.bind(SocketAddr::new(from, 0))?;
        let tcp = sock.connect(addr).await?;
        let _ = mux::keep_alive(&tcp);
        let name = ServerName::try_from("openseat-agent.invalid").expect("a name");
        let tls = TlsConnector::from(cfg).connect(name, tcp).await?;
        Hub::over(tls, seen).await
    }

    /// yamux over an established TLS stream, and the control stream.
    pub async fn over(tls: TlsStream<TcpStream>, seen: Arc<AgentSeen>) -> io::Result<Hub> {
        let token = tokio_util::sync::CancellationToken::new();
        let mux::Mux {
            control,
            inbound,
            task,
        } = mux::spawn(tls, Mode::Client, token.clone());
        let ctl = control.open_stream().await?;
        let (rd, wr) = tokio::io::split(ctl);
        Ok(Hub {
            control,
            inbound,
            rd,
            wr,
            next_id: 1,
            backlog: VecDeque::new(),
            seen,
            token,
            _session: task,
        })
    }

    /// Sends a control message with the next id (unless it has one).
    pub async fn send(&mut self, mut v: Value) -> Result<u64, ProtoError> {
        let id = match v.get("id") {
            // Kept as given, a hostile one included.
            Some(i) => i.as_u64().unwrap_or(0),
            None => {
                let i = self.next_id;
                self.next_id += 1;
                v["id"] = json!(i);
                i
            }
        };
        // Not `proto::write_msg`, which stops at 1 MiB: an `env` message may
        // be larger.
        self.send_raw(&frame(&v)).await.map_err(ProtoError::Io)?;
        Ok(id)
    }

    /// Sends raw bytes on the control stream (a hostile frame).
    pub async fn send_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.wr.write_all(bytes).await?;
        self.wr.flush().await
    }

    /// The next message from the agent, or the end of the stream.
    pub async fn recv(&mut self, within: Duration) -> Result<Map<String, Value>, String> {
        if let Some(m) = self.backlog.pop_front() {
            return Ok(m);
        }
        match tokio::time::timeout(within, proto::read_msg(&mut self.rd)).await {
            Err(_) => Err("timeout".into()),
            Ok(Ok(m)) => Ok(m),
            Ok(Err(ProtoError::Eof)) => Err("eof".into()),
            Ok(Err(e)) => Err(format!("{e}")),
        }
    }

    /// The first message for which `want` holds; the others stay for later
    /// calls.
    pub async fn recv_where(
        &mut self,
        within: Duration,
        want: impl Fn(&Map<String, Value>) -> bool,
    ) -> Result<Map<String, Value>, String> {
        let deadline = tokio::time::Instant::now() + within;
        if let Some(p) = self.backlog.iter().position(&want) {
            return Ok(self.backlog.remove(p).expect("in range"));
        }
        let mut skipped = Vec::new();
        let r = loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let Ok(m) = tokio::time::timeout(left, proto::read_msg(&mut self.rd)).await else {
                break Err("timeout".to_owned());
            };
            match m {
                Ok(m) if want(&m) => break Ok(m),
                Ok(m) => skipped.push(m),
                Err(ProtoError::Eof) => break Err("eof".to_owned()),
                Err(e) => break Err(format!("{e}")),
            }
        };
        self.backlog.extend(skipped);
        r
    }

    /// Sends a request and waits for the message that answers it (`re`).
    pub async fn request(&mut self, v: Value) -> Result<Map<String, Value>, String> {
        let id = self.send(v).await.map_err(|e| e.to_string())?;
        self.recv_where(Duration::from_secs(15), |m| {
            m.get("re").and_then(Value::as_u64) == Some(id)
        })
        .await
    }

    /// A `hello` as 6.1-B sends it.
    pub fn hello(instance: &str, epoch: u64, member: &str) -> Value {
        json!({"type": "hello", "version": proto::VERSION, "instance": instance, "epoch": epoch, "member_id": member, "hub_time_ms": 0, "hub_boot_ms": crate::deadline::boot_ms()})
    }

    /// Opens a `relay` stream: the header, then bytes.
    pub async fn open_relay(&mut self) -> io::Result<MuxStream> {
        let mut s = self.control.open_stream().await?;
        proto::write_msg(&mut s, &json!({"type": "relay"}))
            .await
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(s)
    }

    /// Opens a `relay` stream that asks for the agent's answer before
    /// data, and reads it: the stream when the application's socket was
    /// opened, the agent's refusal otherwise.
    pub async fn open_relay_acked(&mut self) -> io::Result<Result<MuxStream, Map<String, Value>>> {
        let mut s = self.control.open_stream().await?;
        proto::write_msg(&mut s, &json!({"type": "relay", "ack": true}))
            .await
            .map_err(|e| io::Error::other(e.to_string()))?;
        let answer = proto::read_msg(&mut s)
            .await
            .map_err(|e| io::Error::other(e.to_string()))?;
        if answer.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(Ok(s))
        } else {
            Ok(Err(answer))
        }
    }

    /// Whether the connection has ended, within `within`: the control
    /// stream reads to its end.
    pub async fn ended(&mut self, within: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(left, proto::read_msg(&mut self.rd)).await {
                Err(_) => return false,
                Ok(Err(_)) => return true,
                Ok(Ok(m)) => self.backlog.push_back(m),
            }
        }
    }
}
