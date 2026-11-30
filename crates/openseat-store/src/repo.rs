//! The repository interfaces: the storage contract.
//!
//! Rules every implementation keeps:
//!
//! * An insert carries its id and is safe to repeat: inserting a row that is
//!   already stored with the same content succeeds.
//! * An update is a compare-and-set on `revision`. It returns
//!   [`StoreError::Conflict`] if the stored revision differs; the caller
//!   reads again and retries.
//! * The caller supplies every timestamp.

use crate::model::{Lease, Millis, Space, User};
use openseat_types::event::Event;
use openseat_types::id::{EventId, SpaceId, UserId};
use openseat_types::{Error, ErrorCode};
use std::fmt;
use std::future::Future;

/// Why a storage operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// The row changed since it was read, or an insert repeated an id with
    /// different content.
    Conflict,
    /// A unique name is already taken.
    NameTaken,
    /// The row does not exist.
    NotFound,
    /// Other rows still refer to the row.
    InUse,
    /// The disk is full.
    NoSpace,
    /// The database cannot be used: it is unreachable, damaged, newer than
    /// this program, or in use by another process.
    Unavailable(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Conflict => f.write_str("the record changed since it was read"),
            StoreError::NameTaken => f.write_str("the name is already taken"),
            StoreError::NotFound => f.write_str("the record does not exist"),
            StoreError::InUse => f.write_str("other records still refer to the record"),
            StoreError::NoSpace => f.write_str("the disk is full"),
            StoreError::Unavailable(why) => write!(f, "the database is unavailable: {why}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<StoreError> for Error {
    fn from(e: StoreError) -> Error {
        let code = match e {
            StoreError::Conflict | StoreError::InUse => ErrorCode::ConflictRevision,
            StoreError::NameTaken => ErrorCode::ConflictNameTaken,
            StoreError::NotFound => ErrorCode::RequestNotFound,
            StoreError::NoSpace => ErrorCode::StorageNoSpace,
            StoreError::Unavailable(_) => ErrorCode::StorageDatabaseUnavailable,
        };
        Error::new(code, e.to_string())
    }
}

pub type StoreResult<T> = Result<T, StoreError>;

/// Accounts.
pub trait UserRepo: Send + Sync {
    fn insert_user(&self, user: &User) -> impl Future<Output = StoreResult<()>> + Send;
    fn user(&self, id: UserId) -> impl Future<Output = StoreResult<Option<User>>> + Send;
    fn user_by_name(&self, name: &str) -> impl Future<Output = StoreResult<Option<User>>> + Send;
    /// All accounts, ordered by name.
    fn list_users(&self) -> impl Future<Output = StoreResult<Vec<User>>> + Send;
    /// Stores `user` if its `revision` is the stored one. Returns the row as
    /// stored, with the next revision.
    fn update_user(&self, user: &User) -> impl Future<Output = StoreResult<User>> + Send;
}

/// Spaces.
pub trait SpaceRepo: Send + Sync {
    fn insert_space(&self, space: &Space) -> impl Future<Output = StoreResult<()>> + Send;
    fn space(&self, id: SpaceId) -> impl Future<Output = StoreResult<Option<Space>>> + Send;
    fn space_by_name(&self, name: &str) -> impl Future<Output = StoreResult<Option<Space>>> + Send;
    /// All spaces, ordered by name.
    fn list_spaces(&self) -> impl Future<Output = StoreResult<Vec<Space>>> + Send;
    fn update_space(&self, space: &Space) -> impl Future<Output = StoreResult<Space>> + Send;
    /// Deletes the space if `revision` is the stored one. Deleting a space
    /// that does not exist succeeds, so that the delete is safe to repeat.
    fn delete_space(
        &self,
        id: SpaceId,
        revision: i64,
    ) -> impl Future<Output = StoreResult<()>> + Send;
}

/// Leases.
pub trait LeaseRepo: Send + Sync {
    /// Takes or renews the lease `name` for `holder` until `now + ttl`.
    /// Succeeds if the lease is free, expired, or already held by `holder`.
    /// Returns the lease, or `None` if another holder has it.
    fn acquire_lease(
        &self,
        name: &str,
        holder: &str,
        ttl: Millis,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Option<Lease>>> + Send;

    /// Gives the lease up, if `holder` has it. Otherwise does nothing.
    fn release_lease(
        &self,
        name: &str,
        holder: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<()>> + Send;
}

/// The event log.
pub trait EventRepo: Send + Sync {
    /// Appends events. Safe to repeat: an event already stored is skipped.
    fn insert_events(&self, events: &[Event]) -> impl Future<Output = StoreResult<()>> + Send;

    /// Events, newest first: of one space or of all, older than `before`,
    /// at most `limit`.
    fn list_events(
        &self,
        space: Option<SpaceId>,
        before: Option<EventId>,
        limit: u32,
    ) -> impl Future<Output = StoreResult<Vec<Event>>> + Send;

    /// Deletes events created before `cutoff`. Returns how many.
    fn delete_events_before(&self, cutoff: Millis)
    -> impl Future<Output = StoreResult<u64>> + Send;
}

/// Everything a database implementation provides.
pub trait Store: UserRepo + SpaceRepo + LeaseRepo + EventRepo {}

impl<T: UserRepo + SpaceRepo + LeaseRepo + EventRepo> Store for T {}
