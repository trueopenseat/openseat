//! The pieces of the container backend that speak to the runtime (C72,
//! C93): [`api`], the client of the runtime's HTTP API over its Unix
//! socket; [`spec`], the body of the one call that makes a container; and
//! [`drift`], what the runtime made compared with the plan (C113(3));
//! [`maint`], maintenance containers; [`transfer`], the operation
//! directories through which trees cross (C90); and [`trees`], the kind's
//! trees checked, made and removed (C89, C104).
//!
//! The kind itself is [`kind::PodmanBackend`] (piece 4.3-F): the host's
//! checks ([`check`], [`host`]), the ids ([`ids`]), the runtime and Hub
//! socket directories ([`rundir`]), the address rules ([`netrules`]), the
//! probes ([`establish`]) and when an instance is gone ([`lifetime`]).

pub mod api;
pub mod check;
pub mod drift;
pub mod establish;
pub mod host;
pub mod ids;
pub mod images;
pub mod kind;
pub mod lifetime;
pub mod maint;
pub mod netrules;
pub mod programs;
pub mod rundir;
pub mod spec;
pub mod transfer;
pub mod trees;

pub use kind::PodmanBackend;

/// How long a start waits, while the sources of liveness are untried,
/// for the start that tests them on its container (C151(2)).
pub const GATE_WAIT: std::time::Duration = std::time::Duration::from_secs(15);
