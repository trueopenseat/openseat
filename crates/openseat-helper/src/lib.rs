//! The privileged helper of the systemd backend, `openseat-helper`.
//!
//! It runs as root and does a fixed, short list of things for the Hub,
//! which does not: it starts and stops the Hub's units, and it creates,
//! hands over and removes the directories that instance users own.
//!
//! NOT YET FIT FOR UNTRUSTED CODE. The specification leaves the sandbox
//! open (stage 1, section 6, question Q8) until its experiments have all
//! passed. They were run on systemd 255 of Ubuntu 24.04, in private PID
//! and mount namespaces of a virtual machine
//! (`docs/research/experiments-systemd.md` in the specification
//! repository):
//!
//! *   verified there, and kept verified by `tests/host_systemd.rs` and
//!     the host tests of `openseat-exec` and `openseat-hub`: the unit
//!     template, the D-Bus calls, unit users and their accounts, the
//!     environment hand-over, the filesystem view, the socket
//!     arrangement, the denied network, build units, the probe;
//! *   NOT verified anywhere: resource limits, because that machine's
//!     control groups have no memory, pids or cpu controller; and nothing
//!     at all on a normally booted host;
//! *   NOT solved: with `network = allow` an instance can listen on a TCP
//!     port and reach abstract Unix sockets, and a build can reach every
//!     loopback port. `probe` reports these on every host, and the Hub
//!     then refuses deployments that require the protection.
//!
//! `files`, `request`, `server` and `launch` are also tested without
//! systemd, as root, in temporary directories (`tests/hostile.rs`).
//!
//! The binary is `src/main.rs`. This library exists so that the tests in
//! `tests/` can reach the same code.

pub mod files;
pub mod host;
pub mod launch;
pub mod log;
pub mod network;
pub mod probe;
mod probe_run;
pub mod relay;
pub mod request;
pub mod server;
pub mod systemd;
pub mod unit;
pub mod users;
