//! The Posit Connect extension (stage 3b): Posit Connect's publishing
//! clients talk to the Hub as if it were a Connect server.
//!
//! The routes, behind the feature `server`, act only through the Hub's own
//! API, inside the process, with the caller's token ([`inner::InnerApi`]).
//! The crate depends on `openseat-types` and an HTTP library, and on
//! nothing of the Hub's store, proxy or deployment (C2).

#[cfg(feature = "server")]
pub mod auth;
#[cfg(feature = "server")]
pub mod error;
#[cfg(feature = "server")]
pub mod inner;
#[cfg(feature = "server")]
pub mod router;
#[cfg(feature = "server")]
pub mod settings;
#[cfg(feature = "server")]
pub mod users;

#[cfg(feature = "server")]
pub use inner::InnerApi;
#[cfg(feature = "server")]
pub use router::{ServerInfo, route_label, routes};
