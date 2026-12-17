//! What the agent is started with (§4; C27, C28).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

/// The agent's port in a pod (§4 "Messages").
pub const AGENT_PORT: u16 = 7443;

/// The start arguments of an agent. None of them is secret: the instance's
/// id, a one-time value, the installation's id and the Hub's authority
/// certificates (public parts).
#[derive(Clone, Debug)]
pub struct AgentConfig {
    /// The instance's id; the Hub's first message must name it.
    pub instance: String,
    /// The one-time value the agent's certificate binds to its key (C86):
    /// the certificate carries the binding, never the value.
    pub nonce: String,
    /// The installation's id; a Hub certificate must name it.
    pub installation: String,
    /// The authority certificates, PEM, one or two (C27).
    pub authorities: Vec<String>,
    /// Where the agent listens for the Hub. In a pod, every address on
    /// [`AGENT_PORT`].
    pub listen: SocketAddr,
    /// The application's Unix socket, where relayed requests go.
    pub app_socket: PathBuf,
    /// The agent's socket for the launcher, `agent.sock` in the shared
    /// directory.
    pub launcher_socket: PathBuf,
    /// The directory of the instance's log, mounted in this container only.
    /// `None`: output is not kept (it is still written to the agent's own).
    pub log_dir: Option<PathBuf>,
    /// The log's bound, per generation (C30).
    pub log_limit: u64,
    /// A build's package proxy: the port the agent offers on loopback.
    pub proxy_port: Option<u16>,
    /// How long the agent waits for the launcher when the Hub pushes the
    /// environment.
    pub launcher_timeout: Duration,
    /// How often `/proc/net` is read (C62).
    pub listener_poll: Duration,
    /// From the first byte to the end of the TLS handshake. A peer that has
    /// not yet shown a certificate holds a slot of the small pool of
    /// unauthenticated handshakes for at most this long.
    pub handshake_timeout: Duration,
    /// Unauthenticated handshakes at once, in all (M1).
    pub max_preauth: usize,
    /// Of them, from one source address.
    pub max_preauth_per_ip: usize,
    /// From the handshake to the first message.
    pub hello_timeout: Duration,
    /// Authenticated connections at once. They have slots of their own, so
    /// that peers that never get past the handshake cannot take them.
    pub max_connections: usize,
    /// Connections of a build to the package proxy at once. Well below the
    /// streams one yamux connection holds, so that they cannot use them up.
    pub max_proxy_connections: usize,
    /// How long a build's proxy connection waits for a connection of the Hub
    /// when the agent has none, before it is closed.
    pub proxy_hub_wait: Duration,
    /// The Hub socket the agent offers the application, in the pod's shared
    /// directory (from 6.2; C22): each connection to it becomes a
    /// `hub_socket` stream on the newest connection of the Hub. `None`: no
    /// socket, as in a build's, a maintenance pod's or a check pod's.
    pub hub_socket: Option<PathBuf>,
    /// Connections to the Hub socket at once; one beyond is closed at once.
    /// The Hub counts them again for the unit, its space and in all.
    pub max_hub_socket_connections: usize,
    /// The longest a connection to the Hub socket stays open, its waiting
    /// for the Hub included.
    pub hub_socket_life: Duration,
    /// How long a connection to the Hub socket waits for a connection of
    /// the Hub when the agent has none, before it is closed.
    pub hub_socket_wait: Duration,
    /// Notices the agent keeps for a connection that is slow to read them;
    /// beyond it the connection is sent the current state again.
    pub bus_capacity: usize,
}

impl AgentConfig {
    pub fn new(
        instance: &str,
        nonce: &str,
        installation: &str,
        authorities: Vec<String>,
    ) -> AgentConfig {
        AgentConfig {
            instance: instance.to_owned(),
            nonce: nonce.to_owned(),
            installation: installation.to_owned(),
            authorities,
            listen: SocketAddr::from(([0, 0, 0, 0], AGENT_PORT)),
            app_socket: PathBuf::from("app.sock"),
            launcher_socket: PathBuf::from("agent.sock"),
            log_dir: None,
            log_limit: 16 * 1024 * 1024,
            proxy_port: None,
            launcher_timeout: Duration::from_secs(60),
            listener_poll: Duration::from_secs(10),
            handshake_timeout: Duration::from_secs(3),
            max_preauth: 16,
            max_preauth_per_ip: 4,
            hello_timeout: Duration::from_secs(10),
            max_connections: 32,
            max_proxy_connections: 64,
            proxy_hub_wait: Duration::from_secs(120),
            hub_socket: None,
            // As the Hub's own bound of one unit's socket
            // (`MAX_CONNECTIONS`), and its longest connection
            // (`CONNECTION_SECONDS`).
            max_hub_socket_connections: 8,
            hub_socket_life: Duration::from_secs(60),
            hub_socket_wait: Duration::from_secs(10),
            bus_capacity: 256,
        }
    }
}
