//! The Posit Connect extension of True Open Seat Hub.
//!
//! [`convert`] turns a bundle made by Connect's publishing clients into the
//! description of a Hub bundle. It is a pure function of the archive's
//! file list and the files it reads, and is always built: the Hub runs it
//! in a deployment's `convert` phase, and `openseat init` runs it on a
//! directory that holds a `manifest.json`.
//!
//! The routes Connect's clients call are built with the `server` feature.
//! They act only through the Hub's own API, inside the process, with the
//! caller's token ([`inner::InnerApi`]), and on nothing of the Hub's store,
//! proxy or deployment (C2).

pub mod convert;

pub use convert::ConnectConverter;

#[cfg(feature = "server")]
pub mod auth;
#[cfg(feature = "server")]
pub mod bundles;
#[cfg(feature = "server")]
pub mod check;
#[cfg(feature = "server")]
pub mod content;
#[cfg(feature = "server")]
pub mod deploy;
#[cfg(feature = "server")]
pub mod environment;
#[cfg(feature = "server")]
pub mod error;
#[cfg(feature = "server")]
pub mod inner;
#[cfg(feature = "server")]
pub mod legacy;
#[cfg(feature = "server")]
pub mod names;
#[cfg(feature = "server")]
pub mod router;
#[cfg(feature = "server")]
pub mod settings;
#[cfg(feature = "server")]
pub mod slots;
#[cfg(feature = "server")]
pub mod tasks;
#[cfg(feature = "server")]
pub mod users;

#[cfg(feature = "server")]
pub use inner::{InnerApi, InnerFuture};
#[cfg(feature = "server")]
pub use router::{ServerInfo, route_label, routes};
