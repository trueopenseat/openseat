//! yamux over a connection, with tokio's traits (§4 "Messages").
//!
//! The crate used is the libp2p one: each stream keeps its own receive
//! buffer, bounded by its window, so a stream whose reader is slow never
//! holds up the others (a full-duplex relay of a large body would
//! otherwise stall). Its windows start at the yamux default of 256 KiB and
//! grow with the connection's bandwidth-delay product; the agent bounds
//! their total at [`MAX_CONNECTION_WINDOW`] and the streams at
//! [`MAX_STREAMS`].
//!
//! The crate sends no keep-alive pings; the connection's liveness is
//! kept by TCP keep-alive on the socket ([`keep_alive`]): 30 s idle, then
//! a probe every 20 s, three in all, and `TCP_USER_TIMEOUT` of 90 s for
//! data that is not acknowledged, so a peer that is gone for 90 s is
//! noticed by either side.

use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};
use tokio_util::sync::CancellationToken;
use yamux::{Connection, Mode};

/// A stream, as tokio's `AsyncRead` and `AsyncWrite`.
pub type MuxStream = Compat<Counted>;

/// The agent opens no stream while this many are open (both directions
/// counted), one short of [`MAX_STREAMS`], so that a peer's stream that
/// arrives at the same moment does not push yamux over its own limit.
const OUT_LIMIT: usize = MAX_STREAMS - 1;

/// A yamux stream that counts itself in its connection's open streams
/// while it lives.
pub struct Counted {
    inner: yamux::Stream,
    _n: Dec,
}

struct Dec(Arc<AtomicUsize>);
impl Drop for Dec {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Counted {
    fn wrap(s: yamux::Stream, n: &Arc<AtomicUsize>) -> MuxStream {
        n.fetch_add(1, Ordering::Relaxed);
        Counted {
            inner: s,
            _n: Dec(n.clone()),
        }
        .compat()
    }
}

impl futures_io::AsyncRead for Counted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl futures_io::AsyncWrite for Counted {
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
    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_close(cx)
    }
}

/// Streams open at once on one connection.
pub const MAX_STREAMS: usize = 256;

/// The most the receive windows of all streams of a connection add up to.
pub const MAX_CONNECTION_WINDOW: usize = 64 * 1024 * 1024;

pub fn config() -> yamux::Config {
    let mut c = yamux::Config::default();
    c.set_max_num_streams(MAX_STREAMS);
    c.set_max_connection_receive_window(Some(MAX_CONNECTION_WINDOW));
    c
}

type OpenReply = oneshot::Sender<io::Result<MuxStream>>;

/// Opens streams on the connection.
#[derive(Clone)]
pub struct Control(mpsc::Sender<OpenReply>);

impl Control {
    pub async fn open_stream(&self) -> io::Result<MuxStream> {
        let (tx, rx) = oneshot::channel();
        self.0
            .send(tx)
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        rx.await
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?
    }
}

/// A multiplexed connection: how to open streams, and the streams the peer
/// opens.
pub struct Mux {
    pub control: Control,
    pub inbound: mpsc::UnboundedReceiver<MuxStream>,
    pub task: tokio::task::JoinHandle<()>,
}

fn broken(e: yamux::ConnectionError) -> io::Error {
    io::Error::other(e.to_string())
}

/// Runs the connection in a task until the peer ends it, it fails, or
/// `token` is cancelled. When it ends, `token` is cancelled.
pub fn spawn<T>(io: T, mode: Mode, token: CancellationToken) -> Mux
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (open_tx, mut open_rx) = mpsc::channel::<OpenReply>(16);
    let (in_tx, in_rx) = mpsc::unbounded_channel();
    let mut conn = Connection::new(io.compat(), config(), mode);
    let t = token.clone();
    let task = tokio::spawn(async move {
        let mut pending: Option<OpenReply> = None;
        let open = Arc::new(AtomicUsize::new(0));
        let run = poll_fn(|cx| {
            loop {
                let mut progressed = false;
                if pending.is_none()
                    && let Poll::Ready(Some(r)) = open_rx.poll_recv(cx)
                {
                    pending = Some(r);
                    progressed = true;
                }
                // In yamux 0.13 any error of `poll_new_outbound` ends the
                // connection, `TooManyStreams` included, so the agent counts
                // the streams itself and refuses an open at the limit
                // before yamux is asked.
                if pending.is_some() && open.load(Ordering::Relaxed) >= OUT_LIMIT {
                    if let Some(r) = pending.take() {
                        let _ = r.send(Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "too many streams",
                        )));
                    }
                    progressed = true;
                }
                if pending.is_some() {
                    match conn.poll_new_outbound(cx) {
                        Poll::Ready(Ok(s)) => {
                            if let Some(r) = pending.take() {
                                let _ = r.send(Ok(Counted::wrap(s, &open)));
                            }
                            progressed = true;
                        }
                        Poll::Ready(Err(e)) => {
                            if let Some(r) = pending.take() {
                                let _ = r.send(Err(broken(e)));
                            }
                            return Poll::Ready(());
                        }
                        Poll::Pending => {}
                    }
                }
                match conn.poll_next_inbound(cx) {
                    Poll::Ready(Some(Ok(s))) => {
                        if in_tx.send(Counted::wrap(s, &open)).is_err() {
                            return Poll::Ready(());
                        }
                        progressed = true;
                    }
                    Poll::Ready(Some(Err(_))) | Poll::Ready(None) => return Poll::Ready(()),
                    Poll::Pending => {}
                }
                if !progressed {
                    return Poll::Pending;
                }
            }
        });
        tokio::select! { _ = t.cancelled() => {}, _ = run => {} }
        t.cancel();
    });
    Mux {
        control: Control(open_tx),
        inbound: in_rx,
        task,
    }
}

/// TCP keep-alive on a socket: 30 s idle, a probe every 20 s, three in all.
pub fn keep_alive(s: &tokio::net::TcpStream) -> io::Result<()> {
    use rustix::net::sockopt;
    let fd = std::os::fd::AsFd::as_fd(s);
    sockopt::set_socket_keepalive(fd, true)?;
    sockopt::set_tcp_keepidle(fd, Duration::from_secs(30))?;
    sockopt::set_tcp_keepintvl(fd, Duration::from_secs(20))?;
    sockopt::set_tcp_keepcnt(fd, 3)?;
    // Data sent and not acknowledged for 90 s ends the connection too.
    sockopt::set_tcp_user_timeout(fd, 90_000)?;
    Ok(())
}
