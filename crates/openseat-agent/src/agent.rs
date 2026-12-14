//! Starting the agent: the listener, the launcher socket, the report of
//! listening sockets, and the package proxy's loopback port.

use crate::config::AgentConfig;
use crate::conn;
use crate::core::{Core, Registry, Status};
use crate::launcher::{self, LauncherState};
use crate::listeners;
use crate::logs::LogSink;
use crate::pki::{AgentIdentity, HubVerifier, Trust, provider};
use rustls::ServerConfig;
use serde_json::json;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, broadcast};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;

/// A running agent. Dropping it does not stop it; [`RunningAgent::stop`]
/// does.
pub struct RunningAgent {
    core: Arc<Core>,
    addr: SocketAddr,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl RunningAgent {
    /// The address the agent listens on.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// The fingerprint of the agent's certificate, as the Hub records it
    /// at first contact.
    pub fn fingerprint(&self) -> &str {
        &self.core.identity.fingerprint
    }

    /// The highest epoch accepted so far.
    pub fn highest_epoch(&self) -> u64 {
        self.core.highest_epoch()
    }

    /// Connections that have answered their first message.
    pub fn open_connections(&self) -> usize {
        self.core
            .reg
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .conns
            .len()
    }

    /// The authorities held, by fingerprint count.
    pub fn authorities(&self) -> usize {
        self.core.trust.len()
    }

    /// Ends the agent: every connection, the listeners and the tasks.
    pub async fn stop(self) {
        self.core.shutdown.cancel();
        for t in self.tasks {
            let _ = t.await;
        }
    }

    /// Waits until the agent is stopped (a signal, or [`RunningAgent::stop`]).
    pub async fn wait(&self) {
        self.core.shutdown.cancelled().await;
    }

    /// A token that is cancelled when the agent stops.
    pub fn token(&self) -> CancellationToken {
        self.core.shutdown.clone()
    }
}

/// Makes the process not dumpable (C49), so that `/proc/<pid>/environ` and
/// `mem` are not readable to another process of its own user. The binary
/// does it first of all, before any key or secret is in memory.
pub fn make_not_dumpable() -> io::Result<()> {
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
        .map_err(io::Error::from)
}

async fn bind_agent_port(addr: SocketAddr) -> io::Result<TcpListener> {
    // In a pod: every address, the IPv6 wildcard first (dual-stack where
    // the host allows it), the IPv4 wildcard otherwise.
    if addr == SocketAddr::from(([0, 0, 0, 0], addr.port()))
        && let Ok(l) = TcpListener::bind(SocketAddr::from(([0u16; 8], addr.port()))).await
    {
        return Ok(l);
    }
    TcpListener::bind(addr).await
}

/// Starts the agent.
pub async fn start(cfg: AgentConfig) -> io::Result<RunningAgent> {
    let invalid = |m: String| io::Error::new(io::ErrorKind::InvalidInput, m);
    if cfg.authorities.is_empty() {
        return Err(invalid(
            "the agent needs at least one authority certificate".into(),
        ));
    }
    let prov = provider();
    let trust = Arc::new(Trust::new(prov.clone()));
    for pem in &cfg.authorities {
        trust
            .add_pem(pem)
            .map_err(|e| invalid(format!("authority: {e}")))?;
    }
    let identity = AgentIdentity::generate(&cfg.instance, &cfg.nonce).map_err(invalid)?;

    let verifier = Arc::new(HubVerifier::new(
        trust.clone(),
        cfg.installation.clone(),
        prov.clone(),
    ));
    let mut tls = ServerConfig::builder_with_provider(prov)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| invalid(e.to_string()))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.cert.clone()], identity.private_key())
        .map_err(|e| invalid(e.to_string()))?;
    tls.send_tls13_tickets = 0;
    let acceptor = TlsAcceptor::from(Arc::new(tls));

    let log = Some(LogSink::open(cfg.log_dir.as_deref(), cfg.log_limit)?);
    let tcp = bind_agent_port(cfg.listen).await?;
    let addr = tcp.local_addr()?;
    let sock = launcher::bind(&cfg.launcher_socket)?;

    let (bus, _) = broadcast::channel(64);
    let core = Arc::new(Core {
        cfg: cfg.clone(),
        identity,
        trust,
        reg: Mutex::new(Registry::default()),
        status: Mutex::new(Status::default()),
        bus,
        launcher: LauncherState::default(),
        log,
        own_port: std::sync::atomic::AtomicU16::new(addr.port()),
        shutdown: CancellationToken::new(),
    });

    let mut tasks = vec![
        tokio::spawn(launcher::serve(core.clone(), sock)),
        tokio::spawn(accept_loop(core.clone(), tcp, acceptor)),
        tokio::spawn(scan_loop(core.clone())),
        tokio::spawn(sync_loop(core.clone())),
    ];
    if let Some(port) = cfg.proxy_port {
        let l = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
        tasks.push(tokio::spawn(proxy_loop(core.clone(), l)));
    }
    Ok(RunningAgent { core, addr, tasks })
}

async fn accept_loop(core: Arc<Core>, tcp: TcpListener, acceptor: TlsAcceptor) {
    let slots = Arc::new(Semaphore::new(core.cfg.max_connections));
    let next = AtomicU64::new(1);
    loop {
        let (s, _) = tokio::select! {
            _ = core.shutdown.cancelled() => return,
            r = tcp.accept() => match r { Ok(x) => x, Err(_) => { tokio::time::sleep(std::time::Duration::from_millis(50)).await; continue } },
        };
        let _ = crate::mux::keep_alive(&s);
        // More connections than the agent holds get nothing.
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            drop(s);
            continue;
        };
        let id = next.fetch_add(1, Ordering::Relaxed);
        let (core, acceptor) = (core.clone(), acceptor.clone());
        tokio::spawn(async move {
            conn::serve(core, acceptor, s, id).await;
            drop(permit);
        });
    }
}

/// Reads `/proc/net` at the start and then every `listener_poll`, and
/// passes on each listening socket that is new (C62).
async fn scan_loop(core: Arc<Core>) {
    let own = core.own_port.load(Ordering::Relaxed);
    let mut known: Vec<listeners::Listener> = Vec::new();
    let mut tick = tokio::time::interval(core.cfg.listener_poll);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! { _ = core.shutdown.cancelled() => return, _ = tick.tick() => {} }
        let now = tokio::task::spawn_blocking(move || listeners::scan(own))
            .await
            .unwrap_or_default();
        for l in now.iter().filter(|l| !known.contains(l)) {
            core.publish(
                "listener",
                json!({"proto": l.proto, "address": l.address, "port": l.port}),
            );
        }
        core.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .listeners = now.clone();
        known = now;
    }
}

async fn sync_loop(core: Arc<Core>) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
    loop {
        tokio::select! { _ = core.shutdown.cancelled() => return, _ = tick.tick() => {} }
        if core.log.is_some() {
            let c = core.clone();
            let _ = tokio::task::spawn_blocking(move || c.log.as_ref().map(LogSink::sync)).await;
        }
    }
}

/// A build's connections to the package proxy: each becomes a `proxy`
/// stream on the newest connection of the highest epoch (§4).
async fn proxy_loop(core: Arc<Core>, l: TcpListener) {
    loop {
        let s: TcpStream = tokio::select! {
            _ = core.shutdown.cancelled() => return,
            r = l.accept() => match r { Ok((s, _)) => s, Err(_) => continue },
        };
        let core = core.clone();
        tokio::spawn(async move {
            // No connection of the Hub: nothing to carry it to.
            let Some((control, token)) = core.newest_control() else {
                return;
            };
            let Ok(mut stream) = control.open_stream().await else {
                return;
            };
            let header = json!({"type": "proxy"});
            if crate::proto::write_msg(&mut stream, &header).await.is_err() {
                return;
            }
            conn::copy(&token, stream, s).await;
        });
    }
}
