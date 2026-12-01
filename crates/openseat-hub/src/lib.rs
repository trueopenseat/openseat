//! The Hub server: the binary that wires every crate into one process.
//!
//! [`startup`] builds an [`state::App`] from the configuration file and
//! serves it; [`listener`] routes each request by its host to the API and
//! pages ([`api`], [`web`]) or to the proxy; [`check`], [`interpreters`]
//! and [`backup`] are the operator's commands.

pub mod api;
pub mod backup;
pub mod check;
pub mod config;
pub mod interpreters;
pub mod listener;
pub mod origin;
pub mod shutdown;
pub mod startup;
pub mod state;
pub mod web;
