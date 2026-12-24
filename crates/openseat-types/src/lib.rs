//! Shared types of True Open Seat Hub.
//!
//! This crate depends on no other workspace crate. It holds what the server
//! and the CLI must agree on, and the interfaces one crate implements for
//! another.

// The `test-kind` feature adds the backend kind `test`, which a test gives.
// It must never reach a release: a build without debug assertions refuses
// it, and `scripts/build-release.sh` checks that the released Hub refuses
// the kind.
#[cfg(all(feature = "test-kind", not(debug_assertions)))]
compile_error!(
    "the `test-kind` feature of openseat-types adds the backend kind `test`; it is for tests \
     only and must not be in a build without debug assertions"
);

pub mod api;
pub mod config;
pub mod dashboard;
pub mod domain;
pub mod error;
pub mod event;
pub mod fence;
pub mod foreign;
pub mod galaxies;
pub mod helper_protocol;
pub mod id;
pub mod mail;
pub mod pam_protocol;
pub mod params;
pub mod paths;
pub mod permissions;
pub mod plan;
pub mod podman;
pub mod ports;
pub mod project;
pub mod release;
pub mod remote;
pub mod requirements;
pub mod schedule;
pub mod settings;
// The Hub's use of its data directory: only ever on unix, and written
// with what unix gives (a read at an offset, names as bytes). The CLI,
// which is also built for Windows, uses nothing of it.
#[cfg(unix)]
pub mod shared;
pub mod spec;
pub mod stored;
pub mod text;
pub mod units;

pub use error::{Error, ErrorCode, Fault, Result};

/// The version the programs report. It is the workspace's version, unless
/// the build was given `OPENSEAT_RELEASE_VERSION`: `scripts/build-release.sh`
/// sets that to build one source under two versions, which is how the
/// upgrade test gets a package to upgrade to.
pub const VERSION: &str = match option_env!("OPENSEAT_RELEASE_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};
