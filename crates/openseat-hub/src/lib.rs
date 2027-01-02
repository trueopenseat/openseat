//! The Hub server: the binary that wires every crate into one process.
//!
//! [`startup`] builds an [`state::App`] from the configuration file and
//! serves it; [`listener`] routes each request by its host to the API and
//! pages ([`api`], [`web`]) or to the proxy; [`check`], [`interpreters`]
//! [`backup`], [`rotate_keys`], [`db_copy`] and [`containers`] are the operator's commands. [`content_dir`] reads the
//! operator's content types, and [`eval_child`] checks one in a process of
//! its own.

// The compiler follows an asynchronous function through everything it
// waits for. From a request down to a statement on PostgreSQL that is a
// little more than its default of 128 with sqlx 0.9.
#![recursion_limit = "256"]

pub mod agent_authority;
pub mod api;
pub mod backend_records;
pub mod backup;
pub mod certs;
pub mod check;
pub mod check_cluster;
mod check_volumes;
pub mod config;
pub mod containers;
pub mod content_dir;
pub mod dashboard;
pub mod database;
pub mod db_copy;
pub mod drain;
pub mod environment;
pub mod eval_child;
pub mod ext;
pub mod follow;
mod galaxies_off;
pub mod host_accounts;
pub mod hub_lock;
pub mod hub_socket;
pub mod interpreters;
pub mod kubernetes_outside;
pub mod likeness;
pub mod listener;
pub mod membership;
pub mod mounts;
pub mod notify;
pub mod origin;
pub mod placement;
pub mod reaper;
pub mod remote_records;
pub mod remote_sweep;
pub mod rotate_keys;
pub mod safeguards;
pub mod shared;
pub mod shutdown;
pub mod startup;
pub mod state;
pub mod sticky;
pub mod upgrade_check;
pub mod web;
