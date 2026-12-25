//! The request path to instances.
//!
//! The hub's listener hands every request whose host is a space host to
//! [`ProxyService::handle`]. The proxy resolves the space, checks access
//! through the [`openseat_types::ports::AccessDecider`], asks the
//! dispatcher for a slot, and forwards the request over a new connection
//! to the instance, with the Hub's cookies and tokens removed and the
//! viewer's identity added. A script or a document has no instance: its
//! published output is served as files by [`static_output`], after the
//! same checks.
//!
//! What the hub provides: a [`SpaceResolver`] (space by name, from the
//! store with a cache), a [`Connector`] (the backend's `connect` for a
//! lease), and for each HTTP/1 connection a [`framing::Guarded`] wrapper
//! whose watch goes into [`ConnInfo`].

pub mod base_path;
pub mod content_session;
pub mod elsewhere;
pub mod forward;
pub mod framing;
pub mod origin;
pub mod pages;
pub mod resolve;
pub mod rewrite;
mod service;
mod slots;
pub mod static_output;
pub mod upgrade;

pub use forward::{BoxError, ProxyBody};
pub use framing::{FramingWatch, Guarded};
pub use resolve::{Resolved, SpaceResolver, SpaceRoute};
pub use service::{ConnInfo, NO_ACCOUNT_OWNS_IT, ProxyConfig, ProxyService};
pub use slots::{BoxIo, Connector, DispatcherSlots, Grant, Io, Slot, Slots};
pub use upgrade::{OpenAddresses, WebSocketOptions};
