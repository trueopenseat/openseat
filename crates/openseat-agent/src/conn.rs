//! One connection from the Hub: TLS 1.3 with both certificates, yamux, the
//! control stream, and the streams of the relay (§4).
//!
//! A connection counts as accepted only when the agent has answered its
//! first message (C52). Before that it carries no stream the agent
//! answers. After it, the agent keeps the connection's epoch (C32), the
//! authority that vouched for its certificate and that certificate's
//! expiry (C51), and ends the connection when any of them says so.

use crate::core::{AdmitError, ConnEntry, Core, PreauthGuard, TrustError};
use crate::deadline::{Baseline, ConfirmError, ERR_DEADLINE_CAME, Target, boot_ms, deadline_of};
use crate::launcher::{EnvError, StopError, stop_result_json};
use crate::mux::{self, MuxStream};
use crate::pki::{CertInfo, DropOutcome, URI_MEMBER, cert_info, until};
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
use tokio::sync::{Semaphore, mpsc};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use yamux::Mode;

type Msg = Map<String, Value>;

/// Messages that wait for the launcher and run at once, per connection.
const SLOW: usize = 4;

/// What the handlers of one connection share.
struct Ctx {
    core: Arc<Core>,
    epoch: u64,
    authority: String,
    token: CancellationToken,
    out: mpsc::UnboundedSender<Value>,
    next_id: AtomicU64,
    /// The agent's clock minus the Hub's, as this connection has seen it
    /// (C36: a late confirmation is not added to).
    clock: Baseline,
}

impl Ctx {
    fn send(&self, mut v: Value) {
        v["id"] = json!(self.next_id.fetch_add(1, Ordering::Relaxed));
        let _ = self.out.send(v);
    }
    fn ok(&self, re: u64) {
        self.send(proto::ok_msg(re));
    }
    /// `ok` to a change of the authorities, with the ones held after it,
    /// read under the lock the change was made under.
    fn ok_trust(&self, re: u64, held: &[String]) {
        let mut v = proto::ok_msg(re);
        v["authorities"] = json!(held);
        self.send(v);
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
///
/// `pre` is the slot of the pool of unauthenticated handshakes: it is held
/// to the end of the TLS handshake and given back then (M1). `admitted` is
/// the pool of authenticated connections, which peers that never get past
/// the handshake cannot touch.
pub async fn serve(
    core: Arc<Core>,
    acceptor: TlsAcceptor,
    tcp: TcpStream,
    conn_id: u64,
    pre: PreauthGuard,
    admitted: Arc<Semaphore>,
) {
    let _ = tcp.set_nodelay(true);
    let cfg = &core.cfg;
    let evicted = pre.evicted();
    let tls = tokio::select! {
        _ = evicted.cancelled() => return,
        r = tokio::time::timeout(cfg.handshake_timeout, acceptor.accept(tcp)) => match r {
            Ok(Ok(t)) => t,
            _ => return,
        },
    };
    drop(pre);
    let Ok(_permit) = admitted.try_acquire_owned() else {
        return;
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
    // The first sample of the clocks' difference, taken at the arrival.
    let clock = Baseline::default();
    if let Some(hub) = u64_of(&hello, "hub_boot_ms") {
        clock.sample(hub, boot_ms());
    }

    // A lower epoch is told the highest one seen, so that a Hub that still
    // holds the row can tell how far it is behind (C32).
    let refuse = |code: &str, message: &str| {
        let mut v =
            json!({"type": "error", "id": 1, "re": hello_id, "code": code, "message": message});
        if code == ERR_EPOCH_LOWER {
            v["highest_epoch"] = json!(core.highest_epoch());
        }
        v
    };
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
    // `admit` also judges the authority again, under the same lock: it may
    // have been dropped while the connection was starting.
    match core.admit(conn_id, entry) {
        Ok(()) => {}
        Err(AdmitError::Lower(highest)) => {
            let msg = format!("epoch {epoch} is lower than {highest}, which this agent has seen");
            refuse_and_close(&mut rd, &mut wr, &refuse(ERR_EPOCH_LOWER, &msg)).await;
            return;
        }
        Err(AdmitError::Authority) => return,
    }
    let _forget = Forget(core.clone(), conn_id);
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
        clock,
    });
    let mut report_msg = report_msg;
    report_msg["re"] = json!(hello_id);
    ctx.send(report_msg);
    // What happened that this connection did not see.
    for v in current_state(&core, false) {
        ctx.send(v);
    }
    {
        let token = token.clone();
        tokio::spawn(async move {
            while let Some(v) =
                tokio::select! { _ = token.cancelled() => None, v = out_rx.recv() => v }
            {
                match proto::write_msg(&mut wr, &v).await {
                    Ok(()) => {}
                    // A message too large to send is reported, not a
                    // silent close (M4).
                    Err(proto::ProtoError::TooLarge(n)) => {
                        let e = proto::error_msg(
                            ERR_BAD_MESSAGE,
                            &format!("a message of {n} bytes is too large to send"),
                            v.get("re").and_then(Value::as_u64),
                        );
                        if proto::write_msg(&mut wr, &e).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = wr.shutdown().await;
            token.cancel();
        });
    }
    // The control stream's reader: a task, since a read is not cancel-safe.
    // Messages are taken in order, one at a time: the fast ones (trust,
    // unknown types) are handled where they are read; `env` and `stop`,
    // which wait for the launcher, and `finish`, which walks a tree, run
    // apart (at most `SLOW` at once,
    // and the read waits beyond that) and answer by `re`.
    let (msg_tx, mut msg_rx) = mpsc::channel::<Result<(Msg, usize), proto::ProtoError>>(8);
    let slow = Arc::new(Semaphore::new(SLOW));
    {
        let token = token.clone();
        tokio::spawn(async move {
            loop {
                let m = tokio::select! { _ = token.cancelled() => break, m = proto::read_msg_max(&mut rd, proto::MAX_ENV_FRAME) => m };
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
                Some(Ok((m, len))) => {
                    let ty = str_of(&m, "type").unwrap_or("");
                    if ty != "env" && len > proto::MAX_FRAME {
                        ctx.send(proto::error_msg(
                            ERR_BAD_MESSAGE,
                            &proto::ProtoError::TooLarge(len).to_string(),
                            None,
                        ));
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        break;
                    }
                    if ty == "env" || ty == "stop" || ty == "finish" {
                        // No slot free: answered at once, so that the loop
                        // never waits (expiry, streams and notices go on).
                        let Ok(permit) = slow.clone().try_acquire_owned() else {
                            let re = u64_of(&m, "id");
                            ctx.send(proto::error_msg(
                                ERR_NOT_READY,
                                "too many `env`, `stop` and `finish` requests are waiting",
                                re,
                            ));
                            continue;
                        };
                        let ctx = ctx.clone();
                        tokio::spawn(async move {
                            handle(ctx, m).await;
                            drop(permit);
                        });
                    } else {
                        handle(ctx.clone(), m).await;
                    }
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
                // Notices were missed: send the current state again (M4).
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    for v in current_state(&core, true) {
                        ctx.send(v);
                    }
                }
                Err(_) => break,
            },
        }
    }
    token.cancel();
}

/// What a connection may have missed: the last `started`, `exec_failed`
/// and `ended`, and with `with_listeners` the listening sockets (the first
/// 64, as `listener` messages).
fn current_state(core: &Core, with_listeners: bool) -> Vec<Value> {
    let s = core.status.lock().unwrap_or_else(|e| e.into_inner());
    let mut out: Vec<Value> = s
        .last
        .iter()
        .map(|(k, v)| with_type(k, v.clone()))
        .collect();
    if with_listeners {
        for l in s.listeners.iter().take(report::MAX_REPORT_LISTENERS) {
            out.push(
                json!({"type": "listener", "proto": l.proto, "address": l.address, "port": l.port}),
            );
        }
    }
    out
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
    // This agent answers a `relay` stream opened with `ack` before data.
    v["relay_ack"] = json!(true);
    // This agent offers the application a Hub socket when the environment
    // asks for one (`hub_socket` in `env`).
    v["hub_socket"] = json!(true);
    v["instance"] = json!(core.cfg.instance);
    v["highest_epoch"] = json!(core.highest_epoch());
    v["authorities"] = json!(core.trust.fingerprints());
    v["listeners"] = report::listeners_json(&listeners);
    v["listeners_truncated"] = json!(listeners.len().saturating_sub(report::MAX_REPORT_LISTENERS));
    v["launcher"] = json!(core.launcher.is_connected());
    v["env_handed"] = json!(core.launcher.env_handed());
    v
}

/// One control message after `hello`.
async fn handle(ctx: Arc<Ctx>, mut m: Msg) {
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
        "env" => {
            handle_env(&ctx, id, &m).await;
            clear_payload(&mut m);
        }
        "trust_add" => match str_of(&m, "certificate") {
            Some(pem) => {
                match ctx
                    .core
                    .add_authority(pem, &ctx.authority, ctx.epoch, &ctx.token)
                {
                    Ok(held) => ctx.ok_trust(id, &held),
                    Err(TrustError::Bad(e)) => ctx.err(ERR_BAD_MESSAGE, &e, id),
                    // Its own authority was dropped, or it was replaced:
                    // nothing is changed and the connection ends.
                    Err(_) => ctx.token.cancel(),
                }
            }
            None => ctx.err(ERR_BAD_MESSAGE, "`certificate` is a PEM string", id),
        },
        "trust_drop" => match str_of(&m, "fingerprint") {
            Some(fp) => {
                let fp = fp.to_ascii_lowercase();
                match ctx
                    .core
                    .drop_authority(&fp, &ctx.authority, ctx.epoch, &ctx.token)
                {
                    Err(TrustError::Gone) => ctx.token.cancel(),
                    Err(_) => ctx.err(
                        ERR_BAD_MESSAGE,
                        "a connection cannot drop the authority that vouches for it",
                        id,
                    ),
                    Ok((DropOutcome::Last, _)) => {
                        ctx.err(ERR_BAD_MESSAGE, "the last authority is not dropped", id)
                    }
                    Ok((_, held)) => ctx.ok_trust(id, &held),
                }
            }
            None => ctx.err(ERR_BAD_MESSAGE, "`fingerprint` is a string", id),
        },
        "stop" => match u64_of(&m, "grace_ms") {
            Some(g) => match ctx
                .core
                .launcher
                .stop(&ctx.core, ctx.epoch, &ctx.token, g)
                .await
            {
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
                // The connection was cut or replaced: nobody to tell.
                Err(StopError::Cancelled) => {}
            },
            None => ctx.err(ERR_BAD_MESSAGE, "`grace_ms` is an unsigned integer", id),
        },
        // The moving deadline of the workload (C36).
        "confirm_run" => match str_of(&m, "run_id") {
            Some(run) if !run.is_empty() && run.len() <= 64 => {
                confirm(&ctx, id, &m, Target::Run(run.to_owned()));
            }
            _ => ctx.err(ERR_BAD_MESSAGE, "`run_id` is a run's id", id),
        },
        "confirm_instance" => confirm(&ctx, id, &m, Target::Instance),
        // The finishing checks of C30, for an environment (§5).
        "finish" => handle_finish(&ctx, id, &m).await,
        other => ctx.err(
            ERR_BAD_MESSAGE,
            &format!("unknown message type `{other}`"),
            id,
        ),
    }
}

/// `confirm_run` and `confirm_instance` (C36): the deadline of the pod's
/// workload is `hub_sent_ms` plus `grace_ms`, carried to the agent's clock
/// from boot by the connection's baseline (`crate::deadline`), so that
/// what the message waited for is not added. The confirmation names the
/// connection's own epoch; it is applied under the registry's lock, so
/// that a connection a higher epoch replaced moves nothing.
///
/// ```text
/// confirm_run      { run_id, epoch, grace_ms, hub_sent_ms }
/// confirm_instance { epoch, grace_ms, hub_sent_ms }
/// ok               { re, deadline_ms }
/// error            { re, code: "agent.bad_message" | "agent.deadline_came", message }
/// ```
fn confirm(ctx: &Arc<Ctx>, id: u64, m: &Msg, target: Target) {
    let arrived = boot_ms();
    let (Some(epoch), Some(left), Some(sent)) = (
        u64_of(m, "epoch"),
        u64_of(m, "grace_ms"),
        u64_of(m, "hub_sent_ms"),
    ) else {
        return ctx.err(
            ERR_BAD_MESSAGE,
            "`epoch`, `grace_ms` and `hub_sent_ms` are unsigned integers",
            id,
        );
    };
    if !ctx.clock.is_set() {
        return ctx.err(
            ERR_BAD_MESSAGE,
            "the connection's `hello` carried no `hub_boot_ms`: a confirmation cannot be timed",
            id,
        );
    }
    if epoch != ctx.epoch {
        return ctx.err(
            ERR_BAD_MESSAGE,
            "a confirmation names the epoch of its own connection",
            id,
        );
    }
    // What the message waited for after the Hub stamped it is not added.
    let at = deadline_of(sent, left, ctx.clock.sample(sent, arrived));
    let core = ctx.core.clone();
    match ctx
        .core
        .if_current(ctx.epoch, &ctx.token, || core.deadline.confirm(target, at))
    {
        None => ctx.token.cancel(),
        Some(Ok(at)) => {
            let mut v = proto::ok_msg(id);
            v["deadline_ms"] = json!(at);
            ctx.send(v);
        }
        Some(Err(ConfirmError::Other)) => ctx.err(
            ERR_BAD_MESSAGE,
            "this agent holds the deadline of another workload",
            id,
        ),
        Some(Err(ConfirmError::Came)) => ctx.err(
            ERR_DEADLINE_CAME,
            "the deadline came with no confirmation; the workload is being stopped",
            id,
        ),
    }
}

/// Connects to the application's socket without following a link at its
/// name (S5 C74). The application shares the socket's directory and may
/// put a link there; the name is opened as it is, it must be a socket,
/// and the connection is made to that very file.
async fn connect_app(path: &std::path::Path) -> std::io::Result<UnixStream> {
    use rustix::fs::{FileType, Mode, OFlags};
    use std::os::fd::AsRawFd;
    let held = rustix::fs::open(
        path,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let stat = rustix::fs::fstat(&held)?;
    if !FileType::from_raw_mode(stat.st_mode).is_socket() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the application's socket is not a socket",
        ));
    }
    UnixStream::connect(format!("/proc/self/fd/{}", held.as_raw_fd())).await
}

/// `finish`: the finishing checks of a tree this pod has mounted (§5
/// "Finishing a build or a run", C30). The Hub asks only after the
/// cluster reported the application's container as terminated (C31).
///
/// ```text
/// finish   { what: "environment", path, remove: [name...], max_bytes, max_entries, max_depth }
/// finish   { what: "run", path, max_bytes, max_entries, max_depth }
/// finished { re, entries, directories, files, links, bytes, depth [, listed, list: [{path, size}...]] }
/// error    { re, code: "agent.finish_failed", message, refusal: "content" | "limit" | "io" | "no_space" }
/// ```
///
/// A run's answer lists its files with their sizes when the list fits in
/// a frame ([`RUN_LIST_MOST`]); `listed` says whether it does. Without
/// it the Hub compares the counts only.
async fn handle_finish(ctx: &Arc<Ctx>, id: u64, m: &Msg) {
    use openseat_shim::finish;
    let bad = |why: &str| ctx.err(ERR_BAD_MESSAGE, why, id);
    let Some(what) = str_of(m, "what").and_then(finish::What::parse) else {
        return bad("`what` is `environment` or `run`");
    };
    let Some(path) = str_of(m, "path").filter(|p| p.starts_with('/')) else {
        return bad("`path` is an absolute path");
    };
    let (Some(max_bytes), Some(max_entries), Some(max_depth)) = (
        u64_of(m, "max_bytes"),
        u64_of(m, "max_entries"),
        u64_of(m, "max_depth").and_then(|d| u32::try_from(d).ok()),
    ) else {
        return bad("`max_bytes`, `max_entries` and `max_depth` are unsigned integers");
    };
    let mut remove: Vec<std::ffi::OsString> = Vec::new();
    for name in m
        .get("remove")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        match name.as_str() {
            Some(name) if crate::maintain::is_entry_name(std::ffi::OsStr::new(name)) => {
                remove.push(name.into());
            }
            _ => return bad("`remove` is a list of single names"),
        }
    }
    if what == finish::What::Run && !remove.is_empty() {
        return bad("a run's output has nothing to remove");
    }
    let limits = openseat_shim::Limits {
        max_bytes,
        max_entries,
        max_depth,
    };
    let path = std::path::PathBuf::from(path);
    // The walk blocks: off the runtime's threads.
    let done = tokio::task::spawn_blocking(move || {
        use std::os::fd::AsFd;
        let top = finish::open_tree(&path).map_err(|e| {
            (
                format!("the tree cannot be opened: {e}"),
                finish::code(openseat_shim::RefusalKind::Io),
            )
        })?;
        let names: Vec<&std::ffi::OsStr> =
            remove.iter().map(std::ffi::OsString::as_os_str).collect();
        match what {
            finish::What::Environment => finish::finish_shared(top.as_fd(), &names, limits),
            finish::What::Run => finish::finish_run_shared(top.as_fd(), limits),
        }
        .map_err(|refusal| (refusal.to_string(), finish::code(refusal.kind)))
    })
    .await;
    match done {
        Ok(Ok(done)) => {
            let mut v = crate::maintain::done_json(&done);
            v["type"] = json!("finished");
            v["re"] = json!(id);
            if what == finish::What::Run {
                let list = run_list(&done.files);
                v["listed"] = json!(list.is_some());
                if let Some(list) = list {
                    v["list"] = list;
                }
            }
            ctx.send(v);
        }
        Ok(Err((message, refusal))) => {
            let mut v = proto::error_msg(ERR_FINISH_FAILED, &message, Some(id));
            v["refusal"] = json!(refusal);
            ctx.send(v);
        }
        Err(_) => ctx.err(ERR_FINISH_FAILED, "the finishing did not end", id),
    }
}

/// The most bytes a run's list of files takes in an answer, well within
/// a frame ([`proto::MAX_FRAME`]).
pub const RUN_LIST_MOST: usize = 768 * 1024;

/// A run's files with their sizes, as the answer carries them; `None`
/// when they would take more than [`RUN_LIST_MOST`].
fn run_list(files: &[openseat_shim::walk::FileEntry]) -> Option<Value> {
    let mut size = 0usize;
    let mut list = Vec::with_capacity(files.len());
    for file in files {
        // The path's text with its escapes at worst, and the number.
        size = size.saturating_add(file.path.len() * 6 + 40);
        if size > RUN_LIST_MOST {
            return None;
        }
        list.push(json!({ "path": file.path, "size": file.size }));
    }
    Some(Value::Array(list))
}

async fn handle_env(ctx: &Arc<Ctx>, id: u64, m: &Msg) {
    let Some(list) = m.get("entries").and_then(Value::as_array) else {
        ctx.err(ERR_BAD_MESSAGE, "`entries` is a list", id);
        return;
    };
    let mut entries: Vec<EnvEntry> = Vec::with_capacity(list.len());
    let mut total = 0usize;
    for e in list {
        let name = e.get("name").and_then(Value::as_str);
        let value = e
            .get("value")
            .and_then(Value::as_str)
            .and_then(|v| base64::engine::general_purpose::STANDARD.decode(v).ok());
        match (name, value) {
            (Some(n), Some(v)) if !n.is_empty() && !n.contains(['=', '\0']) && !v.contains(&0) => {
                total += v.len();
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
    // The limit is the environment file's (raw values). An environment over
    // it is refused here, and the hand-over is not used up.
    if total as u64 > openseat_shim::envfile::MAX_SIZE {
        scrub(&mut entries);
        ctx.err(
            ERR_BAD_MESSAGE,
            "the environment is larger than the limit of 1 MiB",
            id,
        );
        return;
    }
    // The Hub socket first: the application must find it when it starts.
    if m.get("hub_socket").and_then(Value::as_bool) == Some(true)
        && let Err(e) = crate::agent::offer_hub_socket(&ctx.core)
    {
        scrub(&mut entries);
        ctx.err(
            ERR_BAD_MESSAGE,
            &format!("the Hub socket cannot be bound: {e}"),
            id,
        );
        return;
    }
    match ctx
        .core
        .launcher
        .hand_over_env(&ctx.core, ctx.epoch, &ctx.token, entries)
        .await
    {
        Ok(()) => ctx.ok(id),
        Err(EnvError::LauncherMissing) => {
            ctx.err(ERR_LAUNCHER_MISSING, "no launcher connected in time", id)
        }
        Err(EnvError::Refused(why)) => ctx.err(ERR_BAD_MESSAGE, &why, id),
        // The connection was cut or replaced: nothing was handed over for it.
        Err(EnvError::Cancelled) => {}
        Err(EnvError::DeadlineCame) => ctx.err(
            ERR_DEADLINE_CAME,
            "the workload's deadline came: it is not started",
            id,
        ),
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
    // A Hub that asks for it (`ack`) is told whether the application's
    // socket was opened before any byte flows: a stream that only ends
    // does not say that nothing was connected to.
    let ack = header.get("ack").and_then(Value::as_bool) == Some(true);
    let app = match connect_app(&ctx.core.cfg.app_socket).await {
        Ok(a) => a,
        Err(e) => {
            if ack {
                let refusal = json!({
                    "type": "relay_result",
                    "ok": false,
                    "code": proto::ERR_APP_UNREACHABLE,
                    "message": format!("the application's socket was not opened: {e}"),
                });
                let _ = proto::write_msg(&mut s, &refusal).await;
            }
            let _ = s.shutdown().await;
            return;
        }
    };
    if ack
        && proto::write_msg(&mut s, &json!({"type": "relay_result", "ok": true}))
            .await
            .is_err()
    {
        return;
    }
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

fn scrub(entries: &mut [EnvEntry]) {
    for e in entries {
        zeroize::Zeroize::zeroize(&mut e.value);
    }
}

/// Clears the value strings of an `env` message once they are decoded. This
/// is what is cheap: copies the JSON parser made on the way are not
/// tracked, so the agent does not claim more than this.
fn clear_payload(m: &mut Msg) {
    if let Some(Value::Array(list)) = m.get_mut("entries") {
        for e in list {
            if let Some(Value::String(v)) = e.get_mut("value") {
                zeroize::Zeroize::zeroize(v);
            }
        }
    }
}
