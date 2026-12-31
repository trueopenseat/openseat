//! The privileged helper of the systemd backend, `openseat-helper`.
//!
//! It runs as root and does a fixed, short list of things for the Hub,
//! which does not: it starts and stops the Hub's units, and it creates,
//! hands over and removes the directories that instance users own.
//!
//! What the sandbox provides is never assumed. `probe` attempts every
//! forbidden action in probe units on the host at hand, and the Hub
//! refuses deployments that require a protection the probe did not see
//! hold. The specification left the sandbox open (stage 1, section 6,
//! question Q8) until its experiments had passed; they are recorded in
//! `docs/research/experiments-systemd.md` of the specification repository
//! and kept as host tests (`tests/host_systemd.rs`, and the host tests of
//! `openseat-exec` and `openseat-hub`; `scripts/host-tests.sh` runs them):
//!
//! *   the unit template, the D-Bus calls, unit users and their accounts,
//!     the environment hand-over, the filesystem view, the socket
//!     arrangement, build units, the probe;
//! *   the directories of a unit: systemd mounts them by name, so the
//!     unit's first program, which is this helper's, compares what was
//!     mounted with what the helper checked and runs nothing where they
//!     differ (`mounted`);
//! *   the network: every unit has a network namespace of its own. An
//!     instance with `network = allow` gets one that `pasta` (package
//!     `passt`) connects to the outside, outbound only, held by a small
//!     unit of its own (`network`, `unit::network`). A build has an empty
//!     one and reaches its proxy through a relay to a Unix socket
//!     (`relay`). So a port a unit binds and an abstract Unix socket it
//!     opens are reachable by nothing outside it;
//! *   resource limits, on hosts whose control groups have the memory,
//!     pids and cpu controllers.
//!
//! Not verified anywhere: hosts with AppArmor profiles for instances,
//! a host with public IPv6 (the IPv6 of instances was tested on a network
//! made for the test), other distributions than Ubuntu 24.04, a second
//! person's reading of this crate, a 24-hour run.
//!
//! `files`, `request`, `server` and `launch` are also tested without
//! systemd, as root, in temporary directories (`tests/hostile.rs`).
//!
//! The binary is `src/main.rs`. This library exists so that the tests in
//! `tests/` can reach the same code.

pub mod deadline;
pub mod files;
pub mod host;
pub mod ids;
pub mod launch;
pub mod log;
pub mod mounted;
pub mod network;
pub mod output;
pub mod probe;
mod probe_run;
mod probe_shared;
pub mod project_filter;
pub mod relay;
pub mod request;
pub mod run;
pub mod server;
pub mod systemd;
pub mod unit;
pub mod unit_elixir;
pub mod users;
pub mod volumes;
pub mod watch;
