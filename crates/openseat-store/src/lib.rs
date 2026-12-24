//! The metadata store.
//!
//! The rest of the Hub uses the repository interfaces of [`repo`], written
//! in terms of the domain and not of SQL. [`sqlite`] implements them, and
//! [`postgres`] (stage 5) a second time. [`conformance`] is the test suite
//! that defines the contract; every implementation runs it.

pub mod any;
pub mod conformance;
pub mod copy;
pub mod events;
pub mod hold;
pub mod ident;
pub mod model;
pub mod notify_body;
mod placement;
#[cfg(feature = "postgres")]
pub mod postgres;
pub mod releases;
pub mod repo;
pub mod sqlite;
#[cfg(feature = "testing")]
pub mod testing_faults;
#[cfg(feature = "testing")]
pub mod testing_galaxies;
#[cfg(feature = "testing")]
pub mod testing_postgres;
#[cfg(feature = "testing")]
pub mod testing_roles;

pub use any::{
    DatabaseKind, Follow, Following, HeldMember, HubHold, HubStore, MemberHold, pin_task,
    under_lease,
};
pub use hold::{LeaseTiming, MEMBER_WRITES_FOR, lease_clock, process_identity};
pub use repo::{StoreError, StoreResult};
