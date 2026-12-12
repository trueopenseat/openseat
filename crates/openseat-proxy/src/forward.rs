//! Forwarding a request to an instance: who the client is, the connection
//! to the instance, the time limit, and what happens when the instance
//! fails.

use crate::slots::{BoxIo, Slot};
use bytes::Bytes;
use http::{HeaderMap, Request, Response, StatusCode};
use http_body_util::combinators::UnsyncBoxBody;
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper_util::rt::TokioIo;
use openseat_types::config::{TrustedProxy, any_trusted};
use openseat_types::error::ErrorCode;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::task::JoinHandle;
use tokio::time::{Instant, Sleep};

/// The error of a body the proxy passes on.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The body of every response of the proxy, and of every request it sends
/// to an instance.
pub type ProxyBody = UnsyncBoxBody<Bytes, BoxError>;

/// Who sent a request, as far as the Hub can tell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Forwarded {
    /// The client's address.
    pub client: IpAddr,
    /// Whether the client used HTTPS.
    pub https: bool,
    /// The host the client asked for, with its port if it gave one.
    pub host: String,
    /// The `X-Forwarded-For` value for the instance.
    pub chain: String,
}

fn first_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let text = headers.get(name)?.to_str().ok()?;
    let first = text.split(',').next()?.trim();
    (!first.is_empty()).then_some(first)
}

/// Works out the client's address, scheme and host. `X-Forwarded-For`,
/// `-Proto` and `-Host` count only when the peer is one of the trusted
/// proxies; from any other peer they are discarded.
pub fn forwarded(
    headers: &HeaderMap,
    peer: IpAddr,
    tls: bool,
    host: &str,
    trusted: &[TrustedProxy],
) -> Forwarded {
    let peer = peer.to_canonical();
    let is_trusted = |addr: &IpAddr| any_trusted(trusted, *addr);
    if !is_trusted(&peer) {
        return Forwarded {
            client: peer,
            https: tls,
            host: host.to_owned(),
            chain: peer.to_string(),
        };
    }
    let sent: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();
    // The client is the last address in the chain that is not itself a
    // trusted proxy; whatever stands before it is the client's own claim.
    let mut client = peer;
    for entry in sent.iter().rev() {
        let Ok(addr) = entry.parse::<IpAddr>() else {
            break;
        };
        client = addr.to_canonical();
        if !is_trusted(&client) {
            break;
        }
    }
    let mut chain: Vec<String> = sent
        .iter()
        .filter_map(|entry| entry.parse::<IpAddr>().ok())
        .map(|addr| addr.to_string())
        .collect();
    chain.push(peer.to_string());
    let https = match first_value(headers, "x-forwarded-proto") {
        Some(proto) if proto.eq_ignore_ascii_case("https") => true,
        Some(proto) if proto.eq_ignore_ascii_case("http") => false,
        _ => tls,
    };
    Forwarded {
        client,
        https,
        host: first_value(headers, "x-forwarded-host")
            .unwrap_or(host)
            .to_owned(),
        chain: chain.join(", "),
    }
}

/// Why a request did not get an answer from its instance.
#[derive(Debug)]
pub enum ForwardError {
    /// No connection to the instance could be made.
    Connect(String),
    /// The instance closed the connection or answered with something that
    /// is not HTTP.
    Failed(String),
    /// The instance did not answer within the space's `request_timeout`.
    Timeout,
}

impl ForwardError {
    pub fn status(&self) -> StatusCode {
        match self {
            ForwardError::Timeout => StatusCode::GATEWAY_TIMEOUT,
            _ => StatusCode::BAD_GATEWAY,
        }
    }

    /// The reason code. Both cases are the instance being lost to the
    /// request; the status tells them apart.
    pub fn code(&self) -> ErrorCode {
        ErrorCode::InstanceLost
    }

    pub fn message(&self) -> &'static str {
        match self {
            ForwardError::Connect(_) => {
                "The application could not be reached. Try again; if it keeps happening, read the space's logs."
            }
            ForwardError::Failed(_) => {
                "The application closed the connection without a valid answer. Try again; if it keeps happening, read the space's logs."
            }
            ForwardError::Timeout => {
                "The application did not answer within the space's request timeout. Try again, or raise `request_timeout` in the space's settings."
            }
        }
    }

    /// What went wrong underneath, for the Hub's log.
    pub fn cause(&self) -> &str {
        match self {
            ForwardError::Connect(cause) | ForwardError::Failed(cause) => cause,
            ForwardError::Timeout => "request timeout",
        }
    }
}

/// The task that drives the connection to an instance. Dropping it closes
/// the connection.
pub(crate) struct Connection(JoinHandle<()>);

impl Drop for Connection {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Opens a new connection to the instance of `slot` and sends the request
/// on it. Returns when the response's head has arrived.
///
/// A new connection is made for every request: an idle connection that
/// the instance has closed cannot then be mistaken for a failed request.
pub(crate) async fn send(
    slot: &dyn Slot,
    request: Request<ProxyBody>,
    deadline: Instant,
) -> Result<(Response<Incoming>, Connection), ForwardError> {
    let exchange = async {
        let io: BoxIo = slot
            .connect()
            .await
            .map_err(|e| ForwardError::Connect(e.to_string()))?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(io))
            .await
            .map_err(|e| ForwardError::Connect(e.to_string()))?;
        let connection = Connection(tokio::spawn(async move {
            // Its error, if any, also ends `send_request` or the body.
            let _ = connection.with_upgrades().await;
        }));
        let response = sender
            .send_request(request)
            .await
            .map_err(|e| ForwardError::Failed(e.to_string()))?;
        Ok((response, connection))
    };
    match tokio::time::timeout_at(deadline, exchange).await {
        Ok(result) => result,
        Err(_) => Err(ForwardError::Timeout),
    }
}

/// What ends with a response: the slot is given back, the connection to
/// the instance is closed, and the request is counted. All of it happens
/// when this is dropped, so a client that goes away half-way leaks
/// nothing.
pub(crate) struct Finish {
    pub slot: Option<Box<dyn Slot>>,
    pub connection: Option<Connection>,
    pub done: Option<Box<dyn FnOnce() + Send>>,
}

impl Drop for Finish {
    fn drop(&mut self) {
        self.connection.take();
        self.slot.take();
        if let Some(done) = self.done.take() {
            done();
        }
    }
}

/// A response body from an instance. It ends, with an error, when the
/// request's time limit passes; and it gives the slot back as soon as it
/// has ended or is dropped.
pub(crate) struct Tracked {
    inner: Incoming,
    deadline: Pin<Box<Sleep>>,
    finish: Option<Finish>,
}

impl Tracked {
    pub fn new(inner: Incoming, deadline: Instant, finish: Finish) -> Self {
        Self {
            inner,
            deadline: Box::pin(tokio::time::sleep_until(deadline)),
            finish: Some(finish),
        }
    }
}

impl Body for Tracked {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        if self.finish.is_none() {
            return Poll::Ready(None);
        }
        match Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => Poll::Ready(Some(Ok(frame))),
            Poll::Ready(Some(Err(e))) => {
                self.finish.take();
                Poll::Ready(Some(Err(e.into())))
            }
            Poll::Ready(None) => {
                self.finish.take();
                Poll::Ready(None)
            }
            Poll::Pending => match self.deadline.as_mut().poll(cx) {
                Poll::Ready(()) => {
                    self.finish.take();
                    Poll::Ready(Some(Err(
                        "the application did not finish its answer within the request timeout"
                            .into(),
                    )))
                }
                Poll::Pending => Poll::Pending,
            },
        }
    }

    fn is_end_stream(&self) -> bool {
        self.finish.is_none() || self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn tp(text: &str) -> TrustedProxy {
        text.parse().unwrap()
    }

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, HeaderValue::from_static(value));
        }
        map
    }

    const SENT: &[(&str, &str)] = &[
        ("x-forwarded-for", "203.0.113.9, 10.0.0.2"),
        ("x-forwarded-proto", "https"),
        ("x-forwarded-host", "sales.apps.example.com"),
    ];

    #[test]
    fn forwarded_headers_from_an_untrusted_peer_are_discarded() {
        let got = forwarded(
            &headers(SENT),
            ip("198.51.100.7"),
            false,
            "internal:8080",
            &[tp("10.0.0.1")],
        );
        assert_eq!(got.client, ip("198.51.100.7"));
        assert!(!got.https);
        assert_eq!(got.host, "internal:8080");
        assert_eq!(got.chain, "198.51.100.7");
    }

    #[test]
    fn forwarded_headers_from_a_trusted_proxy_are_used() {
        // Two plain addresses, and the same two as a range.
        for trusted in [
            vec![tp("10.0.0.1"), tp("10.0.0.2")],
            vec![tp("10.0.0.0/30")],
        ] {
            let got = forwarded(
                &headers(SENT),
                ip("10.0.0.1"),
                false,
                "internal:8080",
                &trusted,
            );
            assert_eq!(got.client, ip("203.0.113.9"));
            assert!(got.https);
            assert_eq!(got.host, "sales.apps.example.com");
            assert_eq!(got.chain, "203.0.113.9, 10.0.0.2, 10.0.0.1");
        }
    }

    #[test]
    fn the_client_cannot_choose_its_own_address_through_a_trusted_proxy() {
        // The client sent a forged first entry; the proxy appended the
        // address it saw.
        let sent = headers(&[("x-forwarded-for", "127.0.0.1, 203.0.113.9")]);
        let got = forwarded(&sent, ip("10.0.0.1"), true, "h", &[tp("10.0.0.1")]);
        assert_eq!(got.client, ip("203.0.113.9"));
    }

    #[test]
    fn a_trusted_proxy_that_sends_nothing_is_itself_the_client() {
        let got = forwarded(
            &HeaderMap::new(),
            ip("10.0.0.1"),
            true,
            "h",
            &[tp("10.0.0.1")],
        );
        assert_eq!(got.client, ip("10.0.0.1"));
        assert!(got.https);
        assert_eq!(got.chain, "10.0.0.1");
        // Entries that are not addresses are not passed on.
        let sent = headers(&[("x-forwarded-for", "unknown, <script>")]);
        let got = forwarded(&sent, ip("10.0.0.1"), true, "h", &[tp("10.0.0.1")]);
        assert_eq!(got.client, ip("10.0.0.1"));
        assert_eq!(got.chain, "10.0.0.1");
    }

    #[test]
    fn a_peer_inside_a_trusted_range_is_trusted_and_one_outside_is_not() {
        let range = [tp("10.0.0.0/16")];
        let inside = forwarded(&headers(SENT), ip("10.0.200.3"), false, "h", &range);
        assert!(inside.https);
        assert_eq!(inside.client, ip("203.0.113.9"));
        let outside = forwarded(&headers(SENT), ip("10.2.0.1"), false, "h", &range);
        assert!(!outside.https);
        assert_eq!(outside.client, ip("10.2.0.1"));
    }

    #[test]
    fn an_ipv4_peer_seen_through_an_ipv6_socket_is_recognised() {
        let got = forwarded(
            &headers(SENT),
            ip("::ffff:10.0.0.1"),
            false,
            "h",
            &[tp("10.0.0.1")],
        );
        assert!(got.https);
        // The entry before the trusted proxy is the client, whatever it
        // claims stands before itself.
        assert_eq!(got.client, ip("10.0.0.2"));
    }
}
