//! Shared types of True Open Seat Hub.
//!
//! This crate depends on no other workspace crate. It holds what the server
//! and the CLI must agree on, and the interfaces one crate implements for
//! another.

pub mod api;
pub mod config;
pub mod error;
pub mod event;
pub mod helper_protocol;
pub mod id;
pub mod paths;
pub mod plan;
pub mod ports;
pub mod project;
pub mod settings;
pub mod spec;
pub mod units;

pub use error::{Error, ErrorCode, Fault, Result};
