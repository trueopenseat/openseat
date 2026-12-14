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
    /// The one-time value that goes into the agent's certificate.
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
    /// From the first byte to the end of the TLS handshake.
    pub handshake_timeout: Duration,
    /// From the handshake to the first message.
    pub hello_timeout: Duration,
    /// Connections at once (handshaking or open).
    pub max_connections: usize,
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
            handshake_timeout: Duration::from_secs(10),
            hello_timeout: Duration::from_secs(10),
            max_connections: 32,
        }
    }
}
