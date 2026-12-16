//! The agent's side of the launcher socket (§4; C49, C53, C58).
//!
//! `agent.sock` is a Unix socket in the pod's shared directory, mode 0600.
//! The agent accepts **exactly one** connection, and only before it hands
//! over the environment; it closes every other at once. So the workload,
//! which shares the directory, cannot become the "launcher" and take or
//! forge what passes there. The first connection must start with `hello`.
//!
//! What the launcher sends is passed on: `out` goes to the log; `started`,
//! `exec_failed`, `signal_refused` and `ended` become messages to the Hub;
//! `stop_result` answers a `stop`.

use crate::core::Core;
use openseat_shim::wire::{self, EnvEntry, Frame, HEADER_LEN, StopResult, WireError};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

/// How long the launcher has to say `hello` once it has connected.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// Why the environment could not be handed over.
#[derive(Debug, PartialEq, Eq)]
pub enum EnvError {
    /// No launcher connected in time (`agent.launcher_missing`).
    LauncherMissing,
    /// The environment was handed over already, or the frame is too big.
    Refused(String),
    /// The connection was cut or replaced by a higher epoch.
    Cancelled,
    /// The workload's deadline came (C36): nothing is started.
    DeadlineCame,
}

#[derive(Debug, PartialEq, Eq)]
pub enum StopError {
    LauncherMissing,
    /// No `stop_result` in time.
    NoAnswer,
    /// The connection was cut or replaced by a higher epoch.
    Cancelled,
}

/// Clears the values of an environment when it is dropped, on every path.
struct Scrub(Frame);

impl Drop for Scrub {
    fn drop(&mut self) {
        if let Frame::Env { entries } = &mut self.0 {
            for e in entries {
                zeroize::Zeroize::zeroize(&mut e.value);
            }
        }
    }
}

/// Clears bytes when dropped.
struct Scrubbed(Vec<u8>);

impl Drop for Scrubbed {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0);
    }
}

#[derive(Default)]
struct Inner {
    /// A connection was accepted as the launcher's, once.
    accepted: bool,
    env_handed: bool,
    writer: Option<Arc<tokio::sync::Mutex<OwnedWriteHalf>>>,
    stops: Vec<oneshot::Sender<StopResult>>,
}

pub struct LauncherState {
    inner: Mutex<Inner>,
    connected: watch::Sender<bool>,
}

impl Default for LauncherState {
    fn default() -> Self {
        LauncherState {
            inner: Mutex::new(Inner::default()),
            connected: watch::channel(false).0,
        }
    }
}

impl LauncherState {
    pub fn is_connected(&self) -> bool {
        *self.connected.borrow()
    }

    pub fn env_handed(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .env_handed
    }

    /// Hands the environment to the launcher, once, for the connection of
    /// `epoch` with `token`. It waits up to the launcher timeout for the
    /// launcher, and gives up at once if the connection is cut or a higher
    /// epoch is admitted (C32). Whether the hand-over happens is decided
    /// under the registry's lock, which `admit` takes too, so that an
    /// environment of a replaced epoch is never delivered after its
    /// successor was admitted.
    pub async fn hand_over_env(
        &self,
        core: &Core,
        epoch: u64,
        token: &CancellationToken,
        entries: Vec<EnvEntry>,
    ) -> Result<(), EnvError> {
        // The values are cleared on every way out of this function.
        let frame = Scrub(Frame::Env { entries });
        let mut bytes = Scrubbed(frame.0.encode().map_err(|e| {
            EnvError::Refused(format!("the environment does not fit one frame: {e}"))
        })?);
        let mut rx = self.connected.subscribe();
        let up = tokio::select! {
            _ = token.cancelled() => return Err(EnvError::Cancelled),
            r = tokio::time::timeout(core.cfg.launcher_timeout, rx.wait_for(|c| *c)) => r.is_ok_and(|r| r.is_ok()),
        };
        if !up {
            return Err(EnvError::LauncherMissing);
        }
        let committed = core.if_current(epoch, token, || {
            let mut i = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            // The deadline came: the workload is not started (C36).
            if core.deadline.came() {
                return Err(EnvError::DeadlineCame);
            }
            if i.env_handed {
                return Err(EnvError::Refused(
                    "the environment was handed over already".into(),
                ));
            }
            let Some(w) = i.writer.clone() else {
                return Err(EnvError::LauncherMissing);
            };
            i.env_handed = true;
            Ok(w)
        });
        let w = match committed {
            None => return Err(EnvError::Cancelled),
            Some(r) => r?,
        };
        let r = w.lock().await.write_all(&bytes.0).await;
        bytes.0.fill(0);
        r.map_err(|_| EnvError::LauncherMissing)
    }

    /// Tells the launcher to stop the workload and waits for what it did,
    /// for the connection of `epoch` with `token`: nothing is sent once the
    /// connection is replaced, and the wait ends with it.
    pub async fn stop(
        &self,
        core: &Core,
        epoch: u64,
        token: &CancellationToken,
        grace_ms: u64,
    ) -> Result<StopResult, StopError> {
        let (tx, rx) = oneshot::channel();
        let committed = core.if_current(epoch, token, || {
            let mut i = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let w = i.writer.clone()?;
            i.stops.retain(|s| !s.is_closed());
            i.stops.push(tx);
            Some(w)
        });
        let w = match committed {
            None => return Err(StopError::Cancelled),
            Some(None) => return Err(StopError::LauncherMissing),
            Some(Some(w)) => w,
        };
        let bytes = Frame::Stop { grace_ms }
            .encode()
            .map_err(|_| StopError::LauncherMissing)?;
        w.lock()
            .await
            .write_all(&bytes)
            .await
            .map_err(|_| StopError::LauncherMissing)?;
        let wait = Duration::from_millis(grace_ms) + Duration::from_secs(8);
        tokio::select! {
            _ = token.cancelled() => Err(StopError::Cancelled),
            r = tokio::time::timeout(wait, rx) => match r {
                Ok(Ok(r)) => Ok(r),
                _ => Err(StopError::NoAnswer),
            },
        }
    }

    /// The agent's own stop, at the workload's deadline (C36): sent
    /// whatever connection comes or goes, tied to no epoch.
    pub async fn stop_own(&self, grace_ms: u64) -> Result<StopResult, StopError> {
        let (tx, rx) = oneshot::channel();
        let bytes = Frame::Stop { grace_ms }
            .encode()
            .map_err(|_| StopError::LauncherMissing)?;
        let w = {
            let mut i = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(w) = i.writer.clone() else {
                return Err(StopError::LauncherMissing);
            };
            // Those whose waiter gave up are answered by no one.
            i.stops.retain(|s| !s.is_closed());
            i.stops.push(tx);
            w
        };
        if w.lock().await.write_all(&bytes).await.is_err() {
            // The stop was not sent: its waiter goes with it.
            drop(rx);
            self.prune_stops();
            return Err(StopError::LauncherMissing);
        }
        let wait = Duration::from_millis(grace_ms) + Duration::from_secs(8);
        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(r)) => Ok(r),
            _ => Err(StopError::NoAnswer),
        }
    }

    /// Drops the waiters of stops that nobody waits for any more.
    fn prune_stops(&self) {
        let mut i = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        i.stops.retain(|s| !s.is_closed());
    }

    /// Whether the launcher connected once and has gone: there is no other
    /// (the agent accepts one connection).
    pub fn gone(&self) -> bool {
        let i = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        i.accepted && i.writer.is_none()
    }

    /// Waits up to `most` for a launcher to connect; with one connected,
    /// waits `most`.
    pub async fn wait_connected(&self, most: Duration) {
        let mut rx = self.connected.subscribe();
        if *rx.borrow() {
            tokio::time::sleep(most).await;
            return;
        }
        let _ = tokio::time::timeout(most, rx.wait_for(|c| *c)).await;
    }

    fn finish(&self) {
        let mut i = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        i.writer = None;
        i.stops.clear();
        drop(i);
        self.connected.send_replace(false);
    }
}

/// Binds `agent.sock`, mode 0600. A stale file of an earlier run is
/// removed first. The socket is made in a directory of mode 0700 beside it
/// and moved into place once its mode is set, so that it is never there
/// with another mode, and no process-wide `umask` is changed (a thread of
/// the agent that makes a file at the same moment would be affected).
pub fn bind(path: &Path) -> std::io::Result<UnixListener> {
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut r = [0u8; 8];
    rustix::rand::getrandom(&mut r, rustix::rand::GetRandomFlags::empty())?;
    let work = parent.join(format!(
        ".agent-bind-{}",
        r.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::DirBuilder::new().mode(0o700).create(&work)?;
    let tmp = work.join("s");
    let made = (|| {
        let l = UnixListener::bind(&tmp)?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(&tmp, path)?;
        Ok(l)
    })();
    let _ = std::fs::remove_dir_all(&work);
    made
}

/// Reads one frame of the launcher socket from an asynchronous reader.
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<Frame>, WireError> {
    read_frame_from(r, true).await
}

/// Reads a frame that the launcher sends: `env` and `stop` are the agent's
/// to send, so they are refused at the header, before any payload is read.
pub async fn read_launcher_frame<R: AsyncRead + Unpin>(
    r: &mut R,
) -> Result<Option<Frame>, WireError> {
    read_frame_from(r, false).await
}

async fn read_frame_from<R: AsyncRead + Unpin>(
    r: &mut R,
    agent_frames: bool,
) -> Result<Option<Frame>, WireError> {
    let mut h = [0u8; HEADER_LEN];
    let mut got = 0;
    while got < HEADER_LEN {
        let n = r.read(&mut h[got..]).await?;
        if n == 0 {
            return if got == 0 {
                Ok(None)
            } else {
                Err(WireError::Truncated)
            };
        }
        got += n;
    }
    let (ty, len) = wire::parse_header(&h)?;
    if !agent_frames && (ty == wire::T_ENV || ty == wire::T_STOP) {
        return Err(WireError::UnknownType(ty));
    }
    // A growing buffer: what the peer claims is not allocated up front.
    let mut payload = Vec::new();
    let n = r.take(len as u64).read_to_end(&mut payload).await?;
    if n != len {
        return Err(WireError::Truncated);
    }
    Frame::decode(ty, &payload).map(Some)
}

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, f: &Frame) -> Result<(), WireError> {
    let b = f.encode()?;
    w.write_all(&b).await?;
    Ok(())
}

/// The accept loop: the first connection is the launcher's, every other
/// is closed at once, and none is taken after the environment was handed
/// over.
pub async fn serve(core: Arc<Core>, listener: UnixListener) {
    loop {
        let stream = tokio::select! {
            _ = core.shutdown.cancelled() => return,
            r = listener.accept() => match r { Ok((s, _)) => s, Err(_) => continue },
        };
        let first = {
            let mut i = core
                .launcher
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if i.accepted || i.env_handed {
                false
            } else {
                i.accepted = true;
                true
            }
        };
        if !first {
            drop(stream);
            continue;
        }
        let core = core.clone();
        tokio::spawn(async move { run(core, stream).await });
    }
}

async fn run(core: Arc<Core>, stream: tokio::net::UnixStream) {
    let (mut rd, wr) = stream.into_split();
    let hello = tokio::time::timeout(HELLO_TIMEOUT, read_launcher_frame(&mut rd)).await;
    match hello {
        Ok(Ok(Some(Frame::Hello { version, .. }))) if version == wire::VERSION => {}
        _ => return,
    }
    {
        let mut i = core
            .launcher
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        i.writer = Some(Arc::new(tokio::sync::Mutex::new(wr)));
    }
    core.launcher.connected.send_replace(true);
    loop {
        let frame = tokio::select! {
            _ = core.shutdown.cancelled() => break,
            f = read_launcher_frame(&mut rd) => f,
        };
        let frame = match frame {
            Ok(Some(f)) => f,
            _ => break,
        };
        match frame {
            Frame::Started { pid } => core.publish("started", json!({"pid": pid})),
            Frame::Out { stream, data } => {
                if let Some(log) = &core.log {
                    // Waits when the writer is behind: the pressure reaches
                    // the launcher's socket, and nothing else.
                    log.write(stream == wire::Stream::Errors, data).await;
                }
            }
            Frame::ExecFailed { errno, command } => {
                core.publish("exec_failed", json!({"errno": errno, "command": command}));
            }
            Frame::SignalRefused(r) => {
                core.publish(
                    "signal_refused",
                    json!({"signal": r.signal, "target": r.target, "errno": r.errno}),
                );
            }
            Frame::StopResult(r) => {
                let waiters: Vec<_> = core
                    .launcher
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .stops
                    .drain(..)
                    .collect();
                for w in waiters {
                    let _ = w.send(r.clone());
                }
            }
            Frame::Ended(e) => {
                core.publish(
                    "ended",
                    json!({"code": e.code, "signal": e.signal, "deadline": e.deadline}),
                );
            }
            // A launcher sends none of these: it is not the launcher.
            Frame::Hello { .. } | Frame::Env { .. } | Frame::Stop { .. } => break,
        }
    }
    core.launcher.finish();
}

/// The `stop_result` message's fields for the Hub.
pub fn stop_result_json(r: &StopResult) -> Value {
    json!({
        "term_sent": r.term_sent, "kill_sent": r.kill_sent, "ended": r.ended,
        "refused": r.refused.iter().map(|x| json!({"signal": x.signal, "errno": x.errno})).collect::<Vec<_>>(),
    })
}
