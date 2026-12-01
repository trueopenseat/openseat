//! The privileged helper of the systemd backend, `openseat-helper`.
//!
//! It runs as root and does a fixed, short list of things for the Hub,
//! which does not: it starts and stops the Hub's units, and it creates,
//! hands over and removes the directories that instance users own.
//!
//! NOT A VERIFIED SECURITY BOUNDARY. The specification leaves the sandbox
//! open (stage 1, section 6, question Q8) until experiments E1 to E12 have
//! been run on an Ubuntu 24.04 host. This code was written on a machine
//! without systemd and has never started a unit. It is a first
//! implementation for those experiments to confirm or change:
//!
//! *   `unit` and `systemd` (the unit template and the D-Bus calls) are
//!     tested only against a recording fake;
//! *   `files`, `request`, `server` and `launch` (file operations without
//!     following links, validation, the socket, the launcher) are tested
//!     for real, as root, in temporary directories.
//!
//! The binary is `src/main.rs`. This library exists so that the tests in
//! `tests/` can reach the same code.

pub mod files;
pub mod host;
pub mod launch;
pub mod log;
pub mod request;
pub mod server;
pub mod systemd;
pub mod unit;
