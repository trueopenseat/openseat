//! The Hub's way to an agent through the relay (stage 6, §10.2, C85, C87,
//! piece 6.4-E): the Hub's side of `agent_route = "relay"`.
//!
//! A link is one TCP connection from the Hub. Direct, it goes to the pod's
//! address. Through the relay it goes to the relay's exposed address, where
//! the Hub completes an outer TLS 1.3 handshake with its member certificate
//! (the relay's own certificate is not authenticated, Q119), sends one
//! `open` frame naming the pod's address, and, on `opened`, runs the TLS of
//! §4 to the agent over the same bytes. Everything the agent is held to
//! (its certificate bound to the one-time value, the pinned fingerprint,
//! the epoch) is judged by the Hub's own verifier on the inner handshake,
//! so the relay cannot stand in for the agent, and the agent's own
//! verifier judges the Hub's certificate, so the relay cannot stand in for
//! the Hub.

use super::authority::HubIdentity;
use openseat_agent::hub_relay::{Answer, OUTER_NAME, ask_open, outer_client_config};
use openseat_agent::mux::keep_alive;
use rustls::pki_types::ServerName;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

/// How a Hub outside the cluster reaches the relay (C87): the relay's
/// exposed address, and the wait for its answer to `open`, the connection
/// to the agent included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayRoute {
    pub addr: SocketAddr,
    pub open_timeout: Duration,
}

impl RelayRoute {
    pub fn new(addr: SocketAddr, open_timeout: Duration) -> RelayRoute {
        RelayRoute { addr, open_timeout }
    }
}

/// Why a connection through the relay was not made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayFault {
    /// The relay's address does not answer, or the handshake with it
    /// failed.
    Unreachable(String),
    /// The relay answered `refused`: its code and its words.
    Refused { code: String, message: String },
    /// The relay did not answer in time.
    Timeout,
    /// The relay spoke out of turn or out of the protocol, or ended the
    /// connection where its answer was due (what it does with a
    /// certificate it does not accept).
    Protocol(String),
}

impl std::fmt::Display for RelayFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RelayFault::Unreachable(m) => write!(f, "the relay does not answer: {m}"),
            RelayFault::Refused { code, message } => {
                write!(
                    f,
                    "the relay refused to open the pod's address: {code}: {message}"
                )
            }
            RelayFault::Timeout => f.write_str("the relay did not answer in time"),
            RelayFault::Protocol(m) => write!(f, "the relay: {m}"),
        }
    }
}

/// The bytes of a link before the TLS to the agent: the TCP connection to
/// the pod, or the outer TLS stream to the relay that carries it.
pub enum Channel {
    Direct(TcpStream),
    Relayed(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for Channel {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Channel::Direct(s) => Pin::new(s).poll_read(cx, buf),
            Channel::Relayed(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Channel {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Channel::Direct(s) => Pin::new(s).poll_write(cx, buf),
            Channel::Relayed(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Channel::Direct(s) => Pin::new(s).poll_flush(cx),
            Channel::Relayed(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Channel::Direct(s) => Pin::new(s).poll_shutdown(cx),
            Channel::Relayed(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// What the relay said when it opened: the fingerprints of the authorities
/// it holds, which the Hub does not authenticate (advisory, C87).
pub type RelayAuthorities = Vec<String>;

/// Opens the relay's connection to `pod`: the outer handshake, the `open`
/// frame and the answer. `connect_timeout` bounds the connection and the
/// handshake, `route.open_timeout` the answer.
pub async fn open_through(
    route: &RelayRoute,
    identity: &HubIdentity,
    pod: SocketAddr,
    instance: &str,
    connect_timeout: Duration,
) -> Result<(Channel, RelayAuthorities), RelayFault> {
    let cfg = outer_client_config(identity.cert.clone(), identity.private_key())
        .map_err(RelayFault::Protocol)?;
    let tcp = match tokio::time::timeout(connect_timeout, TcpStream::connect(route.addr)).await {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => return Err(RelayFault::Unreachable(e.to_string())),
        Err(_) => {
            return Err(RelayFault::Unreachable(
                "no answer to the connection".into(),
            ));
        }
    };
    let _ = tcp.set_nodelay(true);
    let _ = keep_alive(&tcp);
    let name = ServerName::try_from(OUTER_NAME).map_err(|e| RelayFault::Protocol(e.to_string()))?;
    let handshake = TlsConnector::from(cfg).connect(name, tcp);
    let mut tls = match tokio::time::timeout(connect_timeout, handshake).await {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => return Err(RelayFault::Unreachable(e.to_string())),
        Err(_) => return Err(RelayFault::Timeout),
    };
    match ask_open(&mut tls, &pod.to_string(), instance, route.open_timeout).await {
        Ok(Answer::Opened { authorities }) => Ok((Channel::Relayed(Box::new(tls)), authorities)),
        Ok(Answer::Refused { code, message }) => Err(RelayFault::Refused { code, message }),
        Err(e) if e.contains("did not answer in time") => Err(RelayFault::Timeout),
        // A relay turns a certificate it does not accept away with an
        // alert (TLS 1.3 judges it after the client's handshake is done)
        // or by closing the connection.
        Err(e) if e.contains("closed the connection") || e.contains("alert") => {
            Err(RelayFault::Protocol(
                "it closed the connection where its answer was due: it does not accept the Hub's \
             certificate (an authority or installation it was not started with, or a certificate \
             past its life), or it ended"
                    .to_owned(),
            ))
        }
        Err(e) => Err(RelayFault::Protocol(e)),
    }
}

/// The answer a probe wants of one `open`: whether the relay opened the
/// address or refused it, and nothing of the agent behind it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Asked {
    Opened(RelayAuthorities),
    Refused { code: String, message: String },
}

/// The Hub's questions to the relay that `check` and `rotate-keys` ask
/// (C87): an `open` of one address, ended as soon as it is answered, with
/// no TLS to an agent behind it.
#[derive(Clone)]
pub struct RelayAsk {
    creds: super::authority::HubCredentials,
    route: RelayRoute,
}

impl RelayAsk {
    pub fn new(creds: super::authority::HubCredentials, route: RelayRoute) -> RelayAsk {
        RelayAsk { creds, route }
    }

    pub fn route(&self) -> &RelayRoute {
        &self.route
    }

    /// Asks the relay to open `to`, with the connection's end right after
    /// the answer. `to` is text, so that an address the relay must refuse
    /// for its form (a name) can be asked too.
    pub async fn ask(&self, to: &str, instance: &str) -> Result<Asked, RelayFault> {
        let identity = self
            .creds
            .issue()
            .map_err(|e| RelayFault::Protocol(e.to_string()))?;
        let cfg = outer_client_config(identity.cert.clone(), identity.private_key())
            .map_err(RelayFault::Protocol)?;
        let wait = Duration::from_secs(5);
        let tcp = match tokio::time::timeout(wait, TcpStream::connect(self.route.addr)).await {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => return Err(RelayFault::Unreachable(e.to_string())),
            Err(_) => {
                return Err(RelayFault::Unreachable(
                    "no answer to the connection".into(),
                ));
            }
        };
        let _ = tcp.set_nodelay(true);
        let name =
            ServerName::try_from(OUTER_NAME).map_err(|e| RelayFault::Protocol(e.to_string()))?;
        let mut tls =
            match tokio::time::timeout(wait, TlsConnector::from(cfg).connect(name, tcp)).await {
                Ok(Ok(t)) => t,
                Ok(Err(e)) => return Err(RelayFault::Unreachable(e.to_string())),
                Err(_) => return Err(RelayFault::Timeout),
            };
        match ask_open(&mut tls, to, instance, self.route.open_timeout).await {
            Ok(Answer::Opened { authorities }) => Ok(Asked::Opened(authorities)),
            Ok(Answer::Refused { code, message }) => Ok(Asked::Refused { code, message }),
            Err(e) if e.contains("did not answer in time") => Err(RelayFault::Timeout),
            Err(e) => Err(RelayFault::Protocol(e)),
        }
    }
}

/// The fingerprints of the authorities the relay says it holds, asked by an
/// `open` of `pod`'s agent, the connection ended at once (C87). The list is
/// the relay's own word, which the Hub does not authenticate: it only says
/// whether the relay will carry connections of certificates issued under a
/// new authority.
pub async fn authorities_of(
    creds: &super::authority::HubCredentials,
    route: &RelayRoute,
    pod: SocketAddr,
) -> Result<Vec<String>, String> {
    let ask = RelayAsk::new(creds.clone(), route.clone());
    match ask.ask(&pod.to_string(), "rotation").await {
        Ok(Asked::Opened(list)) => Ok(list),
        Ok(Asked::Refused { code, message }) => Err(format!("it refused {pod}: {code}: {message}")),
        Err(e) => Err(e.to_string()),
    }
}
