//! One connection from the Hub: TLS 1.3 with both certificates, yamux, the
//! control stream, and the streams of the relay (§4).
//!
//! A connection counts as accepted only when the agent has answered its
//! first message (C52). Before that it carries no stream the agent
//! answers. After it, the agent keeps the connection's epoch (C32), the
//! authority that vouched for its certificate and that certificate's
//! expiry (C51), and ends the connection when any of them says so.

use crate::core::{ConnEntry, Core};
use crate::launcher::{EnvError, StopError, stop_result_json};
use crate::mux::{self, MuxStream};
use crate::pki::{CertInfo, URI_MEMBER, cert_info, until};
use crate::proto::{
    self, ERR_BAD_MESSAGE, ERR_EPOCH_LOWER, ERR_FINISH_FAILED, ERR_LAUNCHER_MISSING, ERR_NOT_READY,
    ERR_VERSION, ERR_WRONG_INSTANCE,
};
use crate::report;
use base64::Engine;
use openseat_shim::wire::EnvEntry;
use rustls::pki_types::UnixTime;
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use yamux::Mode;

type Msg = Map<String, Value>;

/// What the handlers of one connection share.
struct Ctx {
    core: Arc<Core>,
    epoch: u64,
    authority: String,
    token: CancellationToken,
    out: mpsc::UnboundedSender<Value>,
    next_id: AtomicU64,
}

impl Ctx {
    fn send(&self, mut v: Value) {
        v["id"] = json!(self.next_id.fetch_add(1, Ordering::Relaxed));
        let _ = self.out.send(v);
    }
    fn ok(&self, re: u64) {
        self.send(proto::ok_msg(re));
    }
    fn err(&self, code: &str, message: &str, re: u64) {
        self.send(proto::error_msg(code, message, Some(re)));
    }
    /// Whether this connection may still act: it is open and no higher
    /// epoch has been accepted.
    fn current(&self) -> bool {
        !self.token.is_cancelled() && self.core.is_current(self.epoch)
    }
}

fn u64_of(m: &Msg, k: &str) -> Option<u64> {
    m.get(k).and_then(Value::as_u64)
}

fn str_of<'a>(m: &'a Msg, k: &str) -> Option<&'a str> {
    m.get(k).and_then(Value::as_str)
}

/// Serves one accepted TCP connection to its end.
pub async fn serve(core: Arc<Core>, acceptor: TlsAcceptor, tcp: TcpStream, conn_id: u64) {
    let _ = tcp.set_nodelay(true);
    let cfg = &core.cfg;
    let tls = match tokio::time::timeout(cfg.handshake_timeout, acceptor.accept(tcp)).await {
        Ok(Ok(t)) => t,
        _ => return,
    };
    let peer = {
        let (_, sc) = tls.get_ref();
        match sc.peer_certificates().and_then(|c| c.first()) {
            Some(c) => c.clone().into_owned(),
            None => return,
        }
    };
    let Ok(info) = cert_info(peer.as_ref()) else {
        return;
    };
    let Some(authority) = core.trust.issuer_of(&peer, UnixTime::now()) else {
        return;
    };

    let token = core.shutdown.child_token();
    let mux::Mux {
        control,
        inbound: mut stream_rx,
        ..
    } = mux::spawn(tls, Mode::Server, token.clone());
    let _guard = token.clone().drop_guard();

    // The first stream the Hub opens is the control stream.
    let first = tokio::select! {
        _ = token.cancelled() => return,
        s = tokio::time::timeout(cfg.hello_timeout, stream_rx.recv()) => match s { Ok(Some(s)) => s, _ => return },
    };
    let (mut rd, mut wr) = tokio::io::split(first);
    let hello = tokio::select! {
        _ = token.cancelled() => return,
        m = tokio::time::timeout(cfg.hello_timeout, proto::read_msg(&mut rd)) => match m { Ok(Ok(m)) => m, _ => return },
    };
    let hello_id = u64_of(&hello, "id").unwrap_or(0);

    let refuse = |code: &str, message: &str| json!({"type": "error", "id": 1, "re": hello_id, "code": code, "message": message});
    let epoch = match check_hello(&core, &info, &hello) {
        Ok(e) => e,
        Err((code, message)) => {
            refuse_and_close(&mut rd, &mut wr, &refuse(code, &message)).await;
            return;
        }
    };

    // Admit it: from here the connection counts, with its epoch and its
    // authority. A higher epoch cancels every lower connection at once.
    let entry = ConnEntry {
        epoch,
        authority: authority.clone(),
        cancel: token.clone(),
        control,
    };
    if let Err(highest) = core.admit(conn_id, entry) {
        let msg = format!("epoch {epoch} is lower than {highest}, which this agent has seen");
        refuse_and_close(&mut rd, &mut wr, &refuse(ERR_EPOCH_LOWER, &msg)).await;
        return;
    }
    let _forget = Forget(core.clone(), conn_id);
    // The authority may have been dropped while the connection was starting.
    if !core.trust.holds(&authority) {
        return;
    }
    // Subscribed before the report, so that nothing is missed.
    let mut bus = core.bus.subscribe();
    // A stream opened before the answer to `hello` gets no answer.
    while stream_rx.try_recv().is_ok() {}

    let report_msg = build_report(&core).await;
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let ctx = Arc::new(Ctx {
        core: core.clone(),
        epoch,
        authority,
        token: token.clone(),
        out: out_tx,
        next_id: AtomicU64::new(1),
    });
    let mut report_msg = report_msg;
    report_msg["re"] = json!(hello_id);
    ctx.send(report_msg);
    // What happened that this connection did not see.
    let replay: Vec<(&'static str, Msg)> = {
        let s = core.status.lock().unwrap_or_else(|e| e.into_inner());
        s.last.iter().map(|(k, v)| (*k, v.clone())).collect()
    };
    for (k, m) in replay {
        ctx.send(with_type(k, m));
    }
    {
        let token = token.clone();
        tokio::spawn(async move {
            while let Some(v) =
                tokio::select! { _ = token.cancelled() => None, v = out_rx.recv() => v }
            {
                if proto::write_msg(&mut wr, &v).await.is_err() {
                    break;
                }
            }
            let _ = wr.shutdown().await;
            token.cancel();
        });
    }
    // The control stream's reader: a task, since a read is not cancel-safe.
    let (msg_tx, mut msg_rx) = mpsc::channel::<Result<Msg, proto::ProtoError>>(8);
    {
        let token = token.clone();
        tokio::spawn(async move {
            loop {
                let m = tokio::select! { _ = token.cancelled() => break, m = proto::read_msg(&mut rd) => m };
                let end = m.is_err();
                if msg_tx.send(m).await.is_err() || end {
                    break;
                }
            }
        });
    }

    let expiry = tokio::time::sleep(until(info.not_after));
    tokio::pin!(expiry);
    loop {
        tokio::select! {
            _ = token.cancelled() => break,
            // The certificate has expired: TLS does not look again, so the
            // agent does (C51).
            _ = &mut expiry => break,
            m = msg_rx.recv() => match m {
                Some(Ok(m)) => {
                    let ctx = ctx.clone();
                    let info = info.clone();
                    tokio::spawn(async move { handle(ctx, info, m).await });
                }
                Some(Err(e)) => {
                    // Not one JSON object, or too large: the stream is no
                    // longer to be trusted.
                    ctx.send(proto::error_msg(ERR_BAD_MESSAGE, &e.to_string(), None));
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    break;
                }
                None => break,
            },
            s = stream_rx.recv() => match s {
                Some(s) => {
                    let ctx = ctx.clone();
                    tokio::spawn(async move { stream(ctx, s).await });
                }
                None => break,
            },
            ev = bus.recv() => match ev {
                Ok((kind, m)) => ctx.send(with_type(kind, m)),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => break,
            },
        }
    }
    token.cancel();
}

/// Sends the refusal, closes the stream, and waits (a moment) for the Hub
/// to close its side, so that the session has written what it was given
/// before the connection is dropped.
async fn refuse_and_close<R, W>(rd: &mut R, wr: &mut W, msg: &Value)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let _ = tokio::time::timeout(Duration::from_secs(3), async {
        let _ = proto::write_msg(wr, msg).await;
        let _ = wr.shutdown().await;
        let mut b = [0u8; 256];
        while let Ok(n) = tokio::io::AsyncReadExt::read(rd, &mut b).await {
            if n == 0 {
                break;
            }
        }
    })
    .await;
}

struct Forget(Arc<Core>, u64);
impl Drop for Forget {
    fn drop(&mut self) {
        self.0.forget(self.1);
    }
}

fn with_type(kind: &str, mut m: Msg) -> Value {
    m.insert("type".into(), json!(kind));
    Value::Object(m)
}

/// Checks a `hello`: its shape, version, instance, member and epoch.
/// Returns the epoch. (The epoch is judged again, under the lock, when the
/// connection is admitted.)
fn check_hello(core: &Core, info: &CertInfo, h: &Msg) -> Result<u64, (&'static str, String)> {
    let bad = |m: &str| Err((ERR_BAD_MESSAGE, m.to_owned()));
    if str_of(h, "type") != Some("hello") {
        return bad("the first message is `hello`");
    }
    if u64_of(h, "id").is_none() {
        return bad("`id` is an unsigned integer");
    }
    match u64_of(h, "version") {
        Some(proto::VERSION) => {}
        Some(v) => {
            return Err((
                ERR_VERSION,
                format!("version {v}; this agent speaks {}", proto::VERSION),
            ));
        }
        None => return bad("`version` is an unsigned integer"),
    }
    match str_of(h, "instance") {
        Some(i) if i == core.cfg.instance => {}
        Some(_) => {
            return Err((
                ERR_WRONG_INSTANCE,
                "this agent runs another instance".into(),
            ));
        }
        None => return bad("`instance` is a string"),
    }
    let Some(epoch) = u64_of(h, "epoch") else {
        return bad("`epoch` is an unsigned integer");
    };
    match (str_of(h, "member_id"), info.one(URI_MEMBER)) {
        (Some(m), Some(c)) if m == c => {}
        _ => return bad("`member_id` is not the member the certificate names"),
    }
    if epoch < core.highest_epoch() {
        return Err((
            ERR_EPOCH_LOWER,
            format!(
                "epoch {epoch} is lower than {}, which this agent has seen",
                core.highest_epoch()
            ),
        ));
    }
    Ok(epoch)
}

async fn build_report(core: &Arc<Core>) -> Value {
    let mut v = tokio::task::spawn_blocking(report::process_facts)
        .await
        .unwrap_or_else(|_| json!({}));
    let listeners = core
        .status
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .listeners
        .clone();
    v["type"] = json!("report");
    v["version"] = json!(proto::VERSION);
    v["agent_version"] = json!(env!("CARGO_PKG_VERSION"));
    v["instance"] = json!(core.cfg.instance);
    v["highest_epoch"] = json!(core.highest_epoch());
    v["listeners"] = report::listeners_json(&listeners);
    v["launcher"] = json!(core.launcher.is_connected());
    v["env_handed"] = json!(core.launcher.env_handed());
    v
}

/// One control message after `hello`.
async fn handle(ctx: Arc<Ctx>, info: CertInfo, m: Msg) {
    let _ = info;
    let id = u64_of(&m, "id");
    let ty = str_of(&m, "type").unwrap_or("").to_owned();
    if ty == "error" || ty == "ok" {
        return;
    }
    let Some(id) = id else {
        ctx.send(proto::error_msg(
            ERR_BAD_MESSAGE,
            "`id` is an unsigned integer",
            None,
        ));
        return;
    };
    // Whatever changes anything is refused to a connection that a higher
    // epoch has replaced (C32).
    if !ctx.current() {
        ctx.token.cancel();
        return;
    }
    match ty.as_str() {
        "hello" => ctx.err(ERR_BAD_MESSAGE, "`hello` is the first message only", id),
        "env" => handle_env(&ctx, id, &m).await,
        "trust_add" => match str_of(&m, "certificate") {
            Some(pem) => match ctx.core.trust.add_pem(pem) {
                Ok(_) => ctx.ok(id),
                Err(e) => ctx.err(ERR_BAD_MESSAGE, &e, id),
            },
            None => ctx.err(ERR_BAD_MESSAGE, "`certificate` is a PEM string", id),
        },
        "trust_drop" => match str_of(&m, "fingerprint") {
            Some(fp) => {
                let fp = fp.to_ascii_lowercase();
                if fp == ctx.authority {
                    ctx.err(
                        ERR_BAD_MESSAGE,
                        "a connection cannot drop the authority that vouches for it",
                        id,
                    );
                } else if ctx.core.trust.holds(&fp) && ctx.core.trust.len() == 1 {
                    ctx.err(ERR_BAD_MESSAGE, "the last authority is not dropped", id);
                } else {
                    ctx.core.trust.drop_authority(&fp);
                    ctx.core.close_authority(&fp);
                    ctx.ok(id);
                }
            }
            None => ctx.err(ERR_BAD_MESSAGE, "`fingerprint` is a string", id),
        },
        "stop" => match u64_of(&m, "grace_ms") {
            Some(g) => match ctx.core.launcher.stop(g).await {
                Ok(r) => {
                    let mut v = stop_result_json(&r);
                    v["type"] = json!("stop_result");
                    v["re"] = json!(id);
                    ctx.send(v);
                }
                Err(StopError::LauncherMissing) => {
                    ctx.err(ERR_LAUNCHER_MISSING, "no launcher is connected", id)
                }
                Err(StopError::NoAnswer) => {
                    ctx.err(ERR_NOT_READY, "the launcher did not answer the stop", id)
                }
            },
            None => ctx.err(ERR_BAD_MESSAGE, "`grace_ms` is an unsigned integer", id),
        },
        // From later pieces: a run's deadline (6.3-B) and the finishing
        // checks of C30.
        "confirm_run" => ctx.err(
            ERR_NOT_READY,
            "`confirm_run` is not supported by this agent",
            id,
        ),
        "finish" => ctx.err(
            ERR_FINISH_FAILED,
            "`finish` is not supported by this agent",
            id,
        ),
        other => ctx.err(
            ERR_BAD_MESSAGE,
            &format!("unknown message type `{other}`"),
            id,
        ),
    }
}

async fn handle_env(ctx: &Arc<Ctx>, id: u64, m: &Msg) {
    let Some(list) = m.get("entries").and_then(Value::as_array) else {
        ctx.err(ERR_BAD_MESSAGE, "`entries` is a list", id);
        return;
    };
    let mut entries = Vec::with_capacity(list.len());
    for e in list {
        let name = e.get("name").and_then(Value::as_str);
        let value = e
            .get("value")
            .and_then(Value::as_str)
            .and_then(|v| base64::engine::general_purpose::STANDARD.decode(v).ok());
        match (name, value) {
            (Some(n), Some(v)) if !n.is_empty() && !n.contains(['=', '\0']) && !v.contains(&0) => {
                entries.push(EnvEntry {
                    name: n.to_owned(),
                    value: v,
                });
            }
            _ => {
                ctx.err(
                    ERR_BAD_MESSAGE,
                    "an entry is a `name` and a base64 `value` with no NUL",
                    id,
                );
                return;
            }
        }
    }
    match ctx
        .core
        .launcher
        .hand_over_env(entries, ctx.core.cfg.launcher_timeout)
        .await
    {
        Ok(()) => ctx.ok(id),
        Err(EnvError::LauncherMissing) => {
            ctx.err(ERR_LAUNCHER_MISSING, "no launcher connected in time", id)
        }
        Err(EnvError::Refused(why)) => ctx.err(ERR_BAD_MESSAGE, &why, id),
    }
}

/// A stream the Hub opened after `hello`: one header frame, then bytes.
async fn stream(ctx: Arc<Ctx>, mut s: MuxStream) {
    let header = tokio::select! {
        _ = ctx.token.cancelled() => return,
        h = tokio::time::timeout(Duration::from_secs(10), proto::read_msg(&mut s)) => match h { Ok(Ok(h)) => h, _ => return },
    };
    if str_of(&header, "type") != Some("relay") || !ctx.current() {
        let _ = s.shutdown().await;
        return;
    }
    let app = match UnixStream::connect(&ctx.core.cfg.app_socket).await {
        Ok(a) => a,
        Err(_) => {
            let _ = s.shutdown().await;
            return;
        }
    };
    copy(&ctx.token, s, app).await;
}

/// Copies both ways until either side ends, or the connection is cut.
pub async fn copy<A, B>(token: &CancellationToken, mut a: A, mut b: B)
where
    A: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    B: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    tokio::select! {
        _ = token.cancelled() => {}
        _ = tokio::io::copy_bidirectional(&mut a, &mut b) => {}
    }
    let _ = a.shutdown().await;
    let _ = b.shutdown().await;
}
