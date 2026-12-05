//! The metadata store.
//!
//! The rest of the Hub uses the repository interfaces of [`repo`], written
//! in terms of the domain and not of SQL. [`sqlite`] implements them, and
//! [`postgres`] (stage 5) a second time. [`conformance`] is the test suite
//! that defines the contract; every implementation runs it.

pub mod conformance;
pub mod events;
pub mod ident;
pub mod model;
#[cfg(feature = "postgres")]
pub mod postgres;
pub mod repo;
pub mod sqlite;

pub use repo::{StoreError, StoreResult};
