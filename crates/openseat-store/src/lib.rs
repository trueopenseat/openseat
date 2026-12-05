//! The metadata store.
//!
//! The rest of the Hub uses the repository interfaces of [`repo`], written
//! in terms of the domain and not of SQL. [`sqlite`] implements them.
//! [`conformance`] is the test suite that defines the contract; every
//! implementation runs it.

pub mod conformance;
pub mod events;
pub mod ident;
pub mod model;
pub mod repo;
pub mod sqlite;

pub use repo::{StoreError, StoreResult};
