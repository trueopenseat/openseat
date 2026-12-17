//! The agent of the Kubernetes kind, network side (stage 6, piece 6.1-A1).
//!
//! The agent is the first container of a content pod. It listens on one
//! port for the Hub, relays requests to the application's Unix socket,
//! hands the environment to the launcher over a socket and writes the
//! application's output to its log. Nothing in the pod connects to the Hub.
//!
//! *   [`pki`]: the agent's key and certificate, made in memory; the Hub's
//!     authorities, which change while it runs; the check of a Hub
//!     certificate.
//! *   [`proto`]: the frames and the error codes of the Hub–agent
//!     connection.
//! *   `conn` (private): a connection: TLS 1.3, yamux, the control stream,
//!     the epoch (C32), the expiry (C51), the relay.
//! *   [`mux`]: yamux over a connection, with tokio's traits.
//! *   [`launcher`]: the launcher's socket, one connection, before the
//!     environment (C53); its frames are `openseat_shim::wire`.
//! *   [`report`] and [`listeners`]: the first-contact report (C28, C55)
//!     and the sockets that listen beyond loopback (C62).
//! *   [`hub_relay`]: `relay`, the relay of a Hub outside the cluster (C87):
//!     a third mode of the binary, which joins the Hub's connection to a
//!     pod's agent and holds no key of either side.
//! *   [`deadline`]: the moving deadline of the pod's workload, held on
//!     the agent's clock from boot (C36).
//! *   [`logs`]: the bounded, rotated log (C30).
//! *   [`copy`]: `--copy-launcher`, what the pod's first container runs:
//!     the launcher into the pod's shared directory (C68 (8)).
//! *   [`maintain`]: `--maintain`, what a maintenance pod runs: a
//!     directory emptied as its writer, or an environment's finishing
//!     checks when the build's agent did not answer (§5, C29, C30).
//! *   [`testkit`]: the Hub's side for tests: an authority, Hub
//!     certificates, and a client that asserts what the agent sends.
//!
//! The library holds no `unsafe`. The environment passes through memory
//! only: it is written to no file, and the process is not dumpable.

pub mod agent;
pub mod config;
mod conn;
pub mod copy;
mod core;
pub mod deadline;
pub mod hub_relay;
pub mod launcher;
pub mod listeners;
pub mod logs;
pub mod maintain;
pub mod mux;
pub mod pki;
pub mod proto;
pub mod report;
pub mod testkit;

pub use agent::{RunningAgent, make_not_dumpable, start};
pub use config::{AGENT_PORT, AgentConfig};
