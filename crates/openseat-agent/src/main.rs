//! `openseat-agent`: the agent of a content pod (stage 6, piece 6.1-A1).
//!
//! ```text
//! openseat-agent --instance <id> --nonce <value> --installation <id> --authority <pem>... ...
//! openseat-agent relay --config-dir <dir> [--listen <address:port>] [--agent-port <port>]
//! openseat-agent [--launcher-source <path>] --copy-launcher <destination>
//! openseat-agent --maintain empty <dir> | finish-environment <dir> <limits...> [<name>...]
//! ```
//!
//! The second form is the relay of a Hub outside the cluster
//! (`openseat_agent::hub_relay`, C87): a Deployment in the Hub's namespace
//! runs the same image with it. The third is what the pod's first container
//! runs: it copies the launcher from the agent's image into the pod's shared
//! directory and ends (`openseat_agent::copy`). The fourth is the command of
//! a maintenance pod's application container (`openseat_agent::maintain`).

use clap::Parser;
use openseat_agent::{AgentConfig, make_not_dumpable, start};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

/// The start arguments: none of them is secret (§2 "Environment").
#[derive(Parser)]
#[command(version, about = "The agent of an Open Seat content pod")]
struct Args {
    /// The instance's id.
    #[arg(long)]
    instance: String,
    /// The one-time value the certificate binds to the agent's key.
    #[arg(long)]
    nonce: String,
    /// The installation's id.
    #[arg(long)]
    installation: String,
    /// An authority certificate of the Hub, PEM text (one or two).
    #[arg(long = "authority", required = true, allow_hyphen_values = true)]
    authorities: Vec<String>,
    /// The address to listen on for the Hub.
    #[arg(long, default_value = "0.0.0.0:7443")]
    listen: SocketAddr,
    /// The application's Unix socket.
    #[arg(long)]
    app_socket: PathBuf,
    /// The agent's socket for the launcher.
    #[arg(long)]
    launcher_socket: PathBuf,
    /// The directory of the instance's log (mounted in this container only).
    #[arg(long)]
    log_dir: Option<PathBuf>,
    /// The log's bound per generation, in bytes.
    #[arg(long, default_value_t = 16 * 1024 * 1024)]
    log_limit: u64,
    /// The port of the package proxy to offer on loopback (builds).
    #[arg(long)]
    proxy_port: Option<u16>,
    /// The Hub socket to offer the application (an instance's pod).
    #[arg(long)]
    hub_socket: Option<PathBuf>,
    /// Seconds to wait for the launcher when the environment arrives.
    #[arg(long, default_value_t = 60)]
    launcher_timeout: u64,
}

#[tokio::main]
async fn main() -> ExitCode {
    // First of all: before any key is made, and before any secret is here.
    if let Err(e) = make_not_dumpable() {
        eprintln!("openseat-agent: cannot make itself not dumpable: {e}");
        return ExitCode::from(70);
    }
    // The pod's first container: copy the launcher, and end. Only the
    // first argument chooses that mode.
    let words: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if openseat_agent::copy::is_copy_request(&words) {
        return ExitCode::from(openseat_agent::copy::run(&words));
    }
    // A maintenance pod's command: one piece of work on one directory.
    if openseat_agent::maintain::is_maintain_request(&words) {
        return ExitCode::from(openseat_agent::maintain::run(&words));
    }
    // The relay of a Hub outside the cluster (C87, piece 6.4-E): the same
    // image, a third mode. Only the first argument chooses it.
    if openseat_agent::hub_relay::is_relay_request(&words) {
        return ExitCode::from(openseat_agent::hub_relay::run(&words).await);
    }
    let a = Args::parse();
    let mut cfg = AgentConfig::new(&a.instance, &a.nonce, &a.installation, a.authorities);
    cfg.listen = a.listen;
    cfg.app_socket = a.app_socket;
    cfg.launcher_socket = a.launcher_socket;
    cfg.log_dir = a.log_dir;
    cfg.log_limit = a.log_limit;
    cfg.proxy_port = a.proxy_port;
    cfg.hub_socket = a.hub_socket;
    cfg.launcher_timeout = Duration::from_secs(a.launcher_timeout);
    let agent = match start(cfg).await {
        Ok(a) => a,
        Err(e) => {
            eprintln!("openseat-agent: cannot start: {e}");
            return ExitCode::from(1);
        }
    };
    // The fingerprint is public: the Hub records it at its first contact.
    eprintln!(
        "openseat-agent: listening on {} fingerprint {}",
        agent.local_addr(),
        agent.fingerprint()
    );
    let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("openseat-agent: cannot watch for signals: {e}");
            return ExitCode::from(1);
        }
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
        _ = agent.wait() => {}
    }
    agent.stop().await;
    ExitCode::SUCCESS
}
