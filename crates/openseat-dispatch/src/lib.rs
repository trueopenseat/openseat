//! Capacity and dispatch: instances, slots, sessions and the scaler.
//!
//! The [`Dispatcher`] keeps, for every space, which instances exist and how
//! their slots are used. Everything is in memory and is rebuilt after a Hub
//! restart from what the backend lists ([`Dispatcher::adopt`]). Nothing here
//! reads or writes the database.
//!
//! How it is built: each space is plain data behind one mutex
//! ([`space`]). A task per space runs a pass over that data at least once
//! per second and whenever something changes; a pass decides what to ask
//! of the backend, and the calls themselves are made outside the mutex,
//! with their results applied in a later short critical section. Every
//! timer goes through [`clock::Clock`], so tests move time by hand.

mod adopt;
mod api;
mod assign;
mod backoff;
pub mod clock;
mod instance;
mod per_user;
mod place;
mod rollout;
mod scaler;
mod session;
mod space;

pub use api::{
    Acquired, AdoptionReport, ChangeFailure, ChangeHandle, DeadlineSource, DeadlineTarget,
    DispatchOptions, Dispatcher, EVICTION_GUARD, Gate, Hold, InstanceStatus, Lease, NotSeen,
    Refusal, Request, RunReservation, SpacePublished, SpaceStatus, SpecTemplate, StartGate, Wait,
    WantedSpec,
};
pub use clock::{Clock, FakeClock, SystemClock};
pub use openseat_types::api::instances::InstanceState;
pub use openseat_types::api::spaces::SpaceState;
pub use place::{ClaimsPaused, Noted, PlacesCompared, StaleSpec};
