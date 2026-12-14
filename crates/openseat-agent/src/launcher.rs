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

/// How long the launcher has to say `hello` once it has connected.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// Why the environment could not be handed over.
#[derive(Debug, PartialEq, Eq)]
pub enum EnvError {
    /// No launcher connected in time (`agent.launcher_missing`).
    LauncherMissing,
    /// The environment was handed over already, or the frame is too big.
    Refused(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum StopError {
    LauncherMissing,
    /// No `stop_result` in time.
    NoAnswer,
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

    async fn wait_connected(&self, timeout: Duration) -> bool {
        let mut rx = self.connected.subscribe();
        tokio::time::timeout(timeout, rx.wait_for(|c| *c))
            .await
            .is_ok_and(|r| r.is_ok())
    }

    fn writer(&self) -> Option<Arc<tokio::sync::Mutex<OwnedWriteHalf>>> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .writer
            .clone()
    }

    /// Hands the environment to the launcher, once. Waits up to `timeout`
    /// for the launcher to be there.
    pub async fn hand_over_env(
        &self,
        entries: Vec<EnvEntry>,
        timeout: Duration,
    ) -> Result<(), EnvError> {
        if !self.wait_connected(timeout).await {
            return Err(EnvError::LauncherMissing);
        }
        let frame = Frame::Env { entries };
        let bytes = frame.encode().map_err(|e| {
            EnvError::Refused(format!("the environment does not fit one frame: {e}"))
        })?;
        let w = {
            let mut i = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if i.env_handed {
                return Err(EnvError::Refused(
                    "the environment was handed over already".into(),
                ));
            }
            let Some(w) = i.writer.clone() else {
                return Err(EnvError::LauncherMissing);
            };
            i.env_handed = true;
            w
        };
        let r = w.lock().await.write_all(&bytes).await;
        let mut bytes = bytes;
        zeroize::Zeroize::zeroize(&mut bytes);
        if let Frame::Env { entries } = frame {
            for mut e in entries {
                zeroize::Zeroize::zeroize(&mut e.value);
            }
        }
        r.map_err(|_| EnvError::LauncherMissing)
    }

    /// Tells the launcher to stop the workload and waits for what it did.
    pub async fn stop(&self, grace_ms: u64) -> Result<StopResult, StopError> {
        let Some(w) = self.writer() else {
            return Err(StopError::LauncherMissing);
        };
        let (tx, rx) = oneshot::channel();
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stops
            .push(tx);
        let bytes = Frame::Stop { grace_ms }
            .encode()
            .map_err(|_| StopError::LauncherMissing)?;
        w.lock()
            .await
            .write_all(&bytes)
            .await
            .map_err(|_| StopError::LauncherMissing)?;
        let wait = Duration::from_millis(grace_ms) + Duration::from_secs(8);
        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(r)) => Ok(r),
            _ => Err(StopError::NoAnswer),
        }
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
    let work = parent.join(format!(".agent-bind-{}", std::process::id()));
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
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).await?;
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
    let hello = tokio::time::timeout(HELLO_TIMEOUT, read_frame(&mut rd)).await;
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
            f = read_frame(&mut rd) => f,
        };
        let frame = match frame {
            Ok(Some(f)) => f,
            _ => break,
        };
        match frame {
            Frame::Started { pid } => core.publish("started", json!({"pid": pid})),
            Frame::Out { stream, data } => {
                if let Some(log) = &core.log {
                    let _ = log.write(stream == wire::Stream::Errors, &data);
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
