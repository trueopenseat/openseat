//! Starting the agent: the listener, the launcher socket, the report of
//! listening sockets, the package proxy's loopback port, and the Hub
//! socket offered to the application.

use crate::config::AgentConfig;
use crate::conn;
use crate::core::{Core, Preauth, Registry, Status};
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
use tokio::sync::{Semaphore, broadcast, watch};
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
    let own_inode = rustix::fs::fstat(&tcp).ok().map(|st| st.st_ino);
    let sock = launcher::bind(&cfg.launcher_socket)?;
    // The application's Hub socket: a Unix socket of mode 0600 in the
    // pod's shared directory, which only this pod's processes reach (C22).
    let hub_socket = match &cfg.hub_socket {
        Some(path) => Some(launcher::bind(path)?),
        None => None,
    };

    let (bus, _) = broadcast::channel(cfg.bus_capacity.max(2));
    let core = Arc::new(Core {
        cfg: cfg.clone(),
        identity,
        trust,
        reg: Mutex::new(Registry::default()),
        status: Mutex::new(Status::default()),
        bus,
        launcher: LauncherState::default(),
        deadline: crate::deadline::DeadlineState::default(),
        log,
        own_inode,
        hub_gen: watch::channel(0).0,
        hub_socket: Mutex::new(hub_socket.is_some()),
        shutdown: CancellationToken::new(),
    });

    let mut tasks = vec![
        tokio::spawn(launcher::serve(core.clone(), sock)),
        tokio::spawn(accept_loop(core.clone(), tcp, acceptor)),
        tokio::spawn(scan_loop(core.clone())),
        tokio::spawn(sync_loop(core.clone())),
        tokio::spawn(crate::deadline::watch(core.clone())),
    ];
    if let Some(port) = cfg.proxy_port {
        let l = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
        tasks.push(tokio::spawn(proxy_loop(core.clone(), l)));
    }
    if let Some(l) = hub_socket {
        tasks.push(tokio::spawn(hub_socket_loop(core.clone(), l)));
    }
    Ok(RunningAgent { core, addr, tasks })
}

async fn accept_loop(core: Arc<Core>, tcp: TcpListener, acceptor: TlsAcceptor) {
    let admitted = Arc::new(Semaphore::new(core.cfg.max_connections));
    let pre = Preauth::new(core.cfg.max_preauth, core.cfg.max_preauth_per_ip);
    let next = AtomicU64::new(1);
    loop {
        let (s, peer) = tokio::select! {
            _ = core.shutdown.cancelled() => return,
            r = tcp.accept() => match r { Ok(x) => x, Err(_) => { tokio::time::sleep(std::time::Duration::from_millis(50)).await; continue } },
        };
        let _ = crate::mux::keep_alive(&s);
        // Handshakes that have shown no certificate have a small pool of
        // their own; when it is full the oldest is cancelled for this one.
        let guard = pre.enter(peer.ip());
        let id = next.fetch_add(1, Ordering::Relaxed);
        let (core, acceptor, admitted) = (core.clone(), acceptor.clone(), admitted.clone());
        tokio::spawn(async move {
            conn::serve(core, acceptor, s, id, guard, admitted).await;
        });
    }
}

/// Reads `/proc/net` at the start and then every `listener_poll`, and
/// passes on each listening socket that is new (C62).
async fn scan_loop(core: Arc<Core>) {
    let own = core.own_inode;
    // What has been passed on, at most `MAX_NEW_PER_SCAN` new ones a scan;
    // the rest follow on the next scans.
    let mut known: Vec<listeners::Listener> = Vec::new();
    let mut tick = tokio::time::interval(core.cfg.listener_poll);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! { _ = core.shutdown.cancelled() => return, _ = tick.tick() => {} }
        let now = tokio::task::spawn_blocking(move || listeners::scan(own))
            .await
            .unwrap_or_default();
        // The state first, then the notices, so that a connection that
        // starts in between sees the report with the listener or the
        // notice, never neither (L4).
        let fresh: Vec<listeners::Listener> = now
            .iter()
            .filter(|l| !known.contains(l))
            .take(MAX_NEW_PER_SCAN)
            .cloned()
            .collect();
        {
            let mut st = core.status.lock().unwrap_or_else(|e| e.into_inner());
            st.listeners = now.clone();
            for l in &fresh {
                let _ = core.bus.send((
                    "listener",
                    match json!({"proto": l.proto, "address": l.address, "port": l.port}) {
                        serde_json::Value::Object(m) => m,
                        _ => Default::default(),
                    },
                ));
            }
        }
        known.retain(|k| now.contains(k));
        known.extend(fresh);
    }
}

/// The most `listener` notices one scan sends.
const MAX_NEW_PER_SCAN: usize = 64;

async fn sync_loop(core: Arc<Core>) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
    loop {
        tokio::select! { _ = core.shutdown.cancelled() => return, _ = tick.tick() => {} }
        if let Some(l) = &core.log {
            l.request_sync();
        }
    }
}

/// A build's connections to the package proxy: each becomes a `proxy`
/// stream on the newest connection of the highest epoch (§4).
async fn proxy_loop(core: Arc<Core>, l: TcpListener) {
    // Well below the streams of one connection, so that a build cannot use
    // them up and tear the connection down (M3).
    let slots = Arc::new(Semaphore::new(core.cfg.max_proxy_connections));
    loop {
        let s: TcpStream = tokio::select! {
            _ = core.shutdown.cancelled() => return,
            r = l.accept() => match r { Ok((s, _)) => s, Err(_) => continue },
        };
        // A connection that is closed with nothing said reads, in the
        // build's tool, as a repository that cannot be reached: each such
        // end is a line of the agent's own output, which the pod's log
        // keeps.
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            eprintln!(
                "openseat-agent: a connection to the package proxy was closed: {} are open, \
                 the most at once",
                core.cfg.max_proxy_connections
            );
            drop(s);
            continue;
        };
        let core = core.clone();
        tokio::spawn(async move {
            let _permit = permit;
            // With no connection of the Hub, the build's connection waits
            // for one, up to `proxy_hub_wait`.
            let Some((control, token)) = wait_for_hub(&core, core.cfg.proxy_hub_wait).await else {
                eprintln!(
                    "openseat-agent: a connection to the package proxy was closed: no \
                     connection of the Hub came to carry it"
                );
                return;
            };
            let mut stream = match control.open_stream().await {
                Ok(stream) => stream,
                Err(e) => {
                    eprintln!(
                        "openseat-agent: a connection to the package proxy was closed: no \
                         stream could be opened to the Hub: {e}"
                    );
                    return;
                }
            };
            let header = json!({"type": "proxy"});
            if let Err(e) = crate::proto::write_msg(&mut stream, &header).await {
                eprintln!(
                    "openseat-agent: a connection to the package proxy was closed: the Hub \
                     did not take its stream: {e}"
                );
                return;
            }
            conn::copy(&token, stream, s).await;
        });
    }
}

/// The application's connections to its Hub socket (from 6.2; C8, C22):
/// each becomes a `hub_socket` stream on the newest connection of the
/// highest epoch, a connection the Hub opened. The agent opens no
/// connection to the Hub: with none of the Hub's, the application's
/// connection waits for one, up to `hub_socket_wait`, and is then closed.
///
/// The stream's header names its type and nothing else: what the
/// application sends follows it as bytes, and the Hub takes the unit from
/// the connection the stream came on, never from the stream.
async fn hub_socket_loop(core: Arc<Core>, l: tokio::net::UnixListener) {
    let slots = Arc::new(Semaphore::new(core.cfg.max_hub_socket_connections));
    loop {
        let s = tokio::select! {
            _ = core.shutdown.cancelled() => return,
            r = l.accept() => match r {
                Ok((s, _)) => s,
                Err(_) => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    continue;
                }
            },
        };
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            eprintln!(
                "openseat-agent: a connection to the Hub socket was closed: {} are open, the \
                 most at once",
                core.cfg.max_hub_socket_connections
            );
            drop(s);
            continue;
        };
        let core = core.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let life = core.cfg.hub_socket_life;
            // The whole of it, the wait for the Hub included, within its
            // life: a connection that idles is closed with the rest.
            let _ = tokio::time::timeout(life, async {
                let Some((control, token)) = wait_for_hub(&core, core.cfg.hub_socket_wait).await
                else {
                    eprintln!(
                        "openseat-agent: a connection to the Hub socket was closed: no \
                         connection of the Hub came to carry it"
                    );
                    return;
                };
                let mut stream = match control.open_stream().await {
                    Ok(stream) => stream,
                    Err(e) => {
                        eprintln!(
                            "openseat-agent: a connection to the Hub socket was closed: no \
                             stream could be opened to the Hub: {e}"
                        );
                        return;
                    }
                };
                let header = json!({"type": HUB_SOCKET_STREAM});
                if let Err(e) = crate::proto::write_msg(&mut stream, &header).await {
                    eprintln!(
                        "openseat-agent: a connection to the Hub socket was closed: the Hub \
                         did not take its stream: {e}"
                    );
                    return;
                }
                conn::copy(&token, stream, s).await;
            })
            .await;
        });
    }
}

/// The type of the streams that carry the application's connections to its
/// Hub socket (§4 "Streams").
pub const HUB_SOCKET_STREAM: &str = "hub_socket";

/// The name of the application's Hub socket, beside the agent's own socket
/// for the launcher in the pod's shared directory.
pub const HUB_SOCKET_NAME: &str = "hub.sock";

/// Offers the application its Hub socket, as the Hub asked with the
/// environment: binds `hub.sock` beside the launcher's socket (mode 0600)
/// and serves it from now on. Asked again, or with one bound from the
/// start, it changes nothing.
pub(crate) fn offer_hub_socket(core: &Arc<Core>) -> std::io::Result<()> {
    let mut bound = core.hub_socket.lock().unwrap_or_else(|e| e.into_inner());
    if *bound {
        return Ok(());
    }
    let path = core.cfg.launcher_socket.with_file_name(HUB_SOCKET_NAME);
    let l = launcher::bind(&path)?;
    tokio::spawn(hub_socket_loop(core.clone(), l));
    *bound = true;
    Ok(())
}

async fn wait_for_hub(
    core: &Arc<Core>,
    wait: std::time::Duration,
) -> Option<(crate::mux::Control, CancellationToken)> {
    let mut rx = core.hub_gen.subscribe();
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        if let Some(h) = core.newest_control() {
            return Some(h);
        }
        tokio::select! {
            _ = core.shutdown.cancelled() => return None,
            _ = tokio::time::sleep_until(deadline) => return None,
            r = rx.changed() => if r.is_err() { return None },
        }
    }
}
