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
//! * A method that changes several rows changes all of them or none.
//! * Rows that expire are expired at the moment `expires_at`: a row is valid
//!   at `now` if `expires_at > now`.

use crate::model::{
    AccessRule, Address, AddressAdded, Approved, Attachment, AttemptPolicy, AuthCode, Bundle,
    Change, ChangeState, Connection, ContentSession, DashboardBinding, DashboardCode,
    DashboardIssue, Deployment, DeploymentSource, DeploymentState, DeviceCode, DeviceCodeId,
    DevicePoll, DeviceStart, DeviceStartLimit, EndWrites, EndedRun, Environment, EnvironmentState,
    Firing, ForeignBundle, Grant, Group, Identity, IdentityId, Integration, Lease, LoginAttempt,
    LoginReservation, LoginReservations, MailCount, Millis, OutboxRow, Output, Owner, Principal,
    ProviderRecord, Review, Run, SamlCaps, SamlFinish, SamlRequest, ScheduleRow, SealedTokens,
    Secret, SecretChange, Session, Source, Space, SpaceHub, SpaceMail, StrayUnit, Token, User,
    Version,
};
use crate::model::{Activated, GoneVariant, PurgedVariant, Remain};
use crate::model::{Admitted, Ended, RunGate, TakeGate, Taken};
use crate::model::{
    AtStart, BackendRow, BackendsAtStart, ImageRow, ImageUseCount, KindClash, ProtectionCheck,
    RebuildRow, RebuildSpaceRow, StoredUid,
};
use crate::model::{
    Beat, Beaten, GoneReport, JoinRule, Joined, LeaseHeld, Leased, Member, MemberActivated,
    NewMember, NodeId,
};
use crate::model::{
    BelowMinimum, Claimed, Dropped, Entry, PlaceClaim, PlacementRow, Restamped, RunningPlaces,
    Unseen,
};
use crate::model::{CacheClaim, ClaimEnd, EnvironmentClaim, EnvironmentClaimed, OldTree};
use crate::model::{
    DeletedCredentials, DueNotify, HookCounted, HookMade, HookRotation, NotifyCaps, NotifyEnqueued,
    NotifyFacts, NotifyRow, NotifySealed, NotifyTold, NotifyWait, PollMarked, SpaceHook,
    SpaceNotify,
};
use crate::model::{DeletedRole, DeploymentEnd, EndedDeployment, GroupWrite, GroupWritten};
use crate::model::{FormerUser, Volume, VolumeMountRow, VolumeStep};
use crate::model::{Galaxy, GalaxyMember, GeneratedValue};
use crate::model::{Inserted, MemberPod, RemoteChange, RemoteInstance, RemoteSweep, Room};
use crate::model::{MoveEvents, MoveTo, MovedSpace, SpaceOffer};
use crate::model::{RoleRow, RoleUse, ServedTree, ServesUploaded, Written};
use openseat_types::api::backends::BackendState;
use openseat_types::api::galaxies::{GalaxyCounts, VolumeState};
use openseat_types::api::integrations::ConnectionState;
use openseat_types::api::rebuilds::{RebuildSpaceState, RebuildState};
use openseat_types::api::runs::RunState;
use openseat_types::event::Event;
use openseat_types::galaxies::GalaxyName;
use openseat_types::id::{
    AddressId, BundleId, ChangeId, ConnectionId, DeliveryId, DeploymentId, EnvironmentId, EventId,
    ForeignBundleId, GalaxyId, GrantId, GroupId, HookId, InstanceId, IntegrationId, MailId,
    OutputId, RebuildId, RunId, SessionId, SpaceId, TokenId, UserId, VersionId, VolumeId,
};
use openseat_types::permissions::RoleKind;
use openseat_types::{Error, ErrorCode};
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::net::IpAddr;
use std::time::Duration;

/// Why a storage operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// The row changed since it was read, or an insert repeated an id with
    /// different content.
    Conflict,
    /// A unique name is already taken.
    NameTaken,
    /// The owner has a space with this non-empty external name already.
    ExternalNameTaken,
    /// The row does not exist.
    NotFound,
    /// Other rows still refer to the row, or the row refers to one that
    /// does not exist.
    InUse,
    /// The space already has a deployment that is not over.
    InProgress,
    /// The change would leave the Hub with no enabled administrator
    /// (`UserRepo::delete_user_keeping_an_admin`). Nothing is written.
    LastAdministrator,
    /// The disk is full.
    NoSpace,
    /// A value the database cannot store, such as a text that holds the
    /// character U+0000 on a database that refuses it. Nothing is written.
    /// The reason is for a person and names no value.
    Invalid(&'static str),
    /// The database cannot be used: it is unreachable, damaged, newer than
    /// this program, or in use by another process.
    Unavailable(String),
    /// The database is not one the store may use, found when it opens it:
    /// its version, its settings, the rights of the role, or connection
    /// settings in the environment (stage 5). The reason names no secret.
    Unsupported(String),
    /// Another program holds the database: the `hub` lease of a Postgres
    /// database has another holder (stage 5, C44).
    HeldElsewhere(String),
    /// A space's container-side id lies outside the range asked for
    /// (C125(2)): the operator changed `space_uids` under a held id. The
    /// text names the space and the id.
    UidOutsideRange(String),
    /// The Hub holds as many records of this kind as it allows (§11 of the
    /// design of roles). Nothing is written.
    TooMany,
    /// The space is owned in a way this release does not know. Only a newer
    /// release changes it (galaxies, DL-4). Nothing is written.
    SpaceElsewhere,
    /// The change would leave the galaxy without an enabled account that
    /// holds `owner` directly (galaxies, GX-15). Nothing is written.
    LastOwner,
    /// The name begins with a galaxy's name and `--`, or a name that is in
    /// use begins with the new galaxy's name and `--` (galaxies, GX-77).
    /// Nothing is written.
    AddressTaken,
    /// The galaxy is at this bound of its own (galaxies, GX-49). Nothing is
    /// written.
    AtLimit { bound: &'static str, max: u64 },
    /// The integrations of these names are attached to the space as its
    /// owner, and a galaxy has no account they could act for (galaxies,
    /// GX-17). Nothing is written.
    OwnerAttachments(Vec<String>),
    /// The offer is past its time (galaxies, GX-18). Nothing is written.
    Expired,
    /// The quotas of all volumes would be more than the file system that
    /// holds them (galaxies, GX-67). Nothing is written.
    NoRoom,
    /// Another space mounts the volume to write, and its writers are not
    /// shared (galaxies, GX-24). Nothing is written.
    WriterTaken,
    /// Another volume has the group or the project that a backend reports
    /// for this one (galaxies, §5). Nothing is written, and the volume does
    /// not become `ready` with these: it is to be abandoned.
    VolumeIdTaken,
}

/// How the text of `Unavailable` begins for a stored value that does not
/// have the form its column must have.
pub(crate) const CORRUPT: &str = "the database holds an invalid value in";
/// How the text of `Unavailable` begins when the server refused the role.
pub(crate) const SIGN_IN_REFUSED: &str = "the server refused the role's sign-in";
/// How the text of `Unavailable` begins when TLS with the server failed.
pub(crate) const TLS_FAILED: &str = "TLS with the database failed";

impl StoreError {
    /// Whether this is a stored value that cannot be read: reading it again
    /// gives the same answer, unlike a database that is away (C56(7)).
    pub fn is_corrupt(&self) -> bool {
        matches!(self, StoreError::Unavailable(why) if why.starts_with(CORRUPT))
    }

    /// Whether asking again gives the same answer: a stored value that
    /// cannot be read, the server's refusal of the role's sign-in, or a
    /// TLS failure (C59(8)). A connection lost or a lock not granted in
    /// time is not lasting: the stalled writer of C58(1) is ended within
    /// 2 s.
    pub fn is_lasting(&self) -> bool {
        match self {
            StoreError::Unavailable(why) => {
                self.is_corrupt() || why.starts_with(SIGN_IN_REFUSED) || why.starts_with(TLS_FAILED)
            }
            _ => true,
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Conflict => f.write_str("the record changed since it was read"),
            StoreError::NameTaken => f.write_str("the name is already taken"),
            StoreError::ExternalNameTaken => {
                f.write_str("you already have a space with this external name")
            }
            StoreError::NotFound => f.write_str("the record does not exist"),
            StoreError::InUse => f.write_str("other records still refer to the record"),
            StoreError::InProgress => f.write_str(
                "the space has a deployment in progress; wait for it to end, or cancel it",
            ),
            StoreError::LastAdministrator => {
                f.write_str("the change would leave no enabled administrator")
            }
            StoreError::NoSpace => f.write_str("the disk is full"),
            StoreError::Invalid(why) => write!(f, "the value cannot be stored: {why}"),
            StoreError::Unavailable(why) => write!(f, "the database is unavailable: {why}"),
            StoreError::Unsupported(why) => write!(f, "the database cannot be used: {why}"),
            StoreError::HeldElsewhere(why) => write!(f, "the database is in use: {why}"),
            StoreError::UidOutsideRange(why) => f.write_str(why),
            StoreError::TooMany => {
                f.write_str("there are as many records of this kind as the Hub allows")
            }
            StoreError::SpaceElsewhere => f.write_str(
                "the space belongs to no account that this release of the Hub knows, and it does \
                 not change such a space; a newer release does",
            ),
            StoreError::LastOwner => f.write_str(
                "the change would leave the galaxy without an enabled account that is its owner",
            ),
            StoreError::AddressTaken => f.write_str(
                "a name may not begin with the name of a galaxy followed by `--`: the addresses \
                 of that galaxy's spaces do",
            ),
            StoreError::AtLimit { bound, max } => {
                write!(f, "the galaxy is at its bound `{bound}`, which is {max}")
            }
            StoreError::OwnerAttachments(names) => write!(
                f,
                "integrations are attached to the space as its owner: {}; a galaxy has no account \
                 they could act for, so detach them first",
                names.join(", ")
            ),
            StoreError::Expired => f.write_str("the offer has expired; ask for a new one"),
            StoreError::NoRoom => f.write_str(
                "the quotas of all volumes together would be more than their file system holds",
            ),
            StoreError::WriterTaken => f.write_str(
                "another space mounts the volume to write, or did a moment ago; mount it read-only, or let the volume \
                 have shared writers",
            ),
            StoreError::VolumeIdTaken => f.write_str(
                "another volume has the group or the project that the backend gave this one",
            ),
        }
    }
}

impl std::error::Error for StoreError {}

/// The message of every answer with `storage.database_unavailable`, on
/// both databases (P5): the cause, which can name a host or a table, goes
/// to the log only.
pub const UNAVAILABLE_MESSAGE: &str = openseat_types::error::DATABASE_UNAVAILABLE_MESSAGE;

/// What a caller is told of a database the store refuses to use; the
/// reason goes to the log.
pub const UNUSABLE_MESSAGE: &str = "The Hub cannot use its database as it is set up now; the \
     administrator finds the cause in the Hub's log.";

/// What a caller is told of a database another Hub holds.
pub const IN_USE_MESSAGE: &str = "Another Hub holds this Hub's database; the administrator finds \
     the holder in the Hub's log.";

/// Words that end a phrase badly once what followed them is cut off.
const DANGLING: &[&str] = &[
    "at", "by", "for", "from", "in", "is", "of", "on", "than", "the", "to", "within", "and",
];

/// The cause an administrator may read (C58(3)): only what the store
/// composed itself, the kind of failure and the code the database gave
/// (`SQLSTATE 55P03`, `SQLite code 5`), never the server's or the driver's
/// text and never a value. `why` is the text of a [`StoreError`]; the kind
/// is its opening phrase, cut where the first name, number, quotation or
/// colon begins, since what follows can be the server's text (a TLS or an
/// I/O error), a path, a holder or a stored value. The whole text goes to
/// the log only (P5, C47).
pub fn composed_cause(why: &str) -> String {
    let end = why
        .find(|c: char| !(c.is_ascii_alphabetic() || c == ' ' || c == '\'' || c == '-'))
        .unwrap_or(why.len());
    let mut words: Vec<&str> = why[..end].split_whitespace().collect();
    while words.last().is_some_and(|w| DANGLING.contains(w)) {
        words.pop();
    }
    let mut cause = if words.len() >= 2 {
        words.join(" ")
    } else {
        "a failure the store does not name".to_owned()
    };
    // The code, from the store's own words only: before any colon.
    let own = &why[..why.find(':').unwrap_or(why.len())];
    if let Some(code) = database_code(own) {
        cause.push_str(&format!(" ({code})"));
    }
    cause
}

/// The first `SQLSTATE XXXXX` or `SQLite code N` in `text`.
fn database_code(text: &str) -> Option<String> {
    for (label, len, valid) in [
        (
            "SQLSTATE ",
            5,
            (|c: char| c.is_ascii_digit() || c.is_ascii_uppercase()) as fn(char) -> bool,
        ),
        ("SQLite code ", 10, |c: char| c.is_ascii_digit()),
    ] {
        if let Some(at) = text.find(label) {
            let code: String = text[at + label.len()..]
                .chars()
                .take_while(|c| valid(*c))
                .take(len)
                .collect();
            if !code.is_empty() {
                return Some(format!("{label}{code}"));
            }
        }
    }
    None
}

impl From<StoreError> for Error {
    fn from(e: StoreError) -> Error {
        match &e {
            StoreError::Unavailable(why) => {
                tracing::warn!("the database is unavailable: {why}");
                return Error::new(ErrorCode::StorageDatabaseUnavailable, UNAVAILABLE_MESSAGE)
                    .with_cause(composed_cause(why));
            }
            // The store's own refusal names schemas, the search path or a
            // holder: for the log, not for a caller (C56(8)).
            StoreError::Unsupported(why) => {
                tracing::warn!("the database cannot be used: {why}");
                return Error::new(ErrorCode::StorageDatabaseUnsupported, UNUSABLE_MESSAGE)
                    .with_cause(composed_cause(why));
            }
            StoreError::HeldElsewhere(why) => {
                tracing::warn!("the database is in use: {why}");
                return Error::new(ErrorCode::StorageDatabaseInUse, IN_USE_MESSAGE)
                    .with_cause(composed_cause(why));
            }
            _ => {}
        }
        let code = match e {
            StoreError::Conflict | StoreError::InUse => ErrorCode::ConflictRevision,
            StoreError::NameTaken => ErrorCode::ConflictNameTaken,
            StoreError::ExternalNameTaken => ErrorCode::SpaceExternalNameTaken,
            StoreError::InProgress => ErrorCode::DeployInProgress,
            StoreError::NotFound => ErrorCode::RequestNotFound,
            StoreError::NoSpace => ErrorCode::StorageNoSpace,
            StoreError::LastAdministrator => ErrorCode::RequestInvalid,
            StoreError::Invalid(_) => ErrorCode::RequestInvalid,
            StoreError::Unavailable(_) => ErrorCode::StorageDatabaseUnavailable,
            StoreError::Unsupported(_) => ErrorCode::StorageDatabaseUnsupported,
            StoreError::HeldElsewhere(_) => ErrorCode::StorageDatabaseInUse,
            StoreError::UidOutsideRange(_) => ErrorCode::BackendRuntimeRefused,
            StoreError::TooMany => ErrorCode::RequestInvalid,
            StoreError::SpaceElsewhere => ErrorCode::NodeSpaceElsewhere,
            StoreError::LastOwner => ErrorCode::GalaxyLastOwner,
            StoreError::AddressTaken => ErrorCode::ConflictAddressTaken,
            StoreError::AtLimit { .. } => ErrorCode::GalaxyAtLimit,
            StoreError::OwnerAttachments(_) => ErrorCode::GalaxyOwnerAttachment,
            StoreError::Expired => ErrorCode::OfferExpired,
            StoreError::NoRoom => ErrorCode::VolumeNoRoom,
            StoreError::WriterTaken => ErrorCode::VolumeWriterTaken,
            StoreError::VolumeIdTaken => ErrorCode::VolumeUnsupported,
        };
        Error::new(code, e.to_string())
    }
}

pub type StoreResult<T> = Result<T, StoreError>;

/// A space's own container-side id, when it lies in the range asked for;
/// otherwise the refusal that names the space (C125(2)). Both stores
/// answer an allocation with it.
pub(crate) fn own_uid_in_range(
    space: SpaceId,
    uid: u32,
    first: u32,
    last: u32,
) -> StoreResult<u32> {
    if (first..=last).contains(&uid) {
        Ok(uid)
    } else {
        Err(StoreError::UidOutsideRange(format!(
            "the space {space} holds the container-side id {uid}, outside the range [{first}, \
             {last}] asked for: a space keeps its id while anything owned by it is left"
        )))
    }
}

/// Accounts.
pub trait UserRepo: Send + Sync {
    fn insert_user(&self, user: &User) -> impl Future<Output = StoreResult<()>> + Send;
    fn user(&self, id: UserId) -> impl Future<Output = StoreResult<Option<User>>> + Send;
    fn user_by_name(&self, name: &str) -> impl Future<Output = StoreResult<Option<User>>> + Send;
    /// The number of a user (stage 3b): given in order of creation and
    /// never again. `None` for a user that does not exist.
    fn user_number(&self, id: UserId) -> impl Future<Output = StoreResult<Option<i64>>> + Send;
    /// All accounts, ordered by name.
    fn list_users(&self) -> impl Future<Output = StoreResult<Vec<User>>> + Send;
    /// All accounts, ordered by name, each with its number, read in one
    /// query.
    fn list_users_numbered(
        &self,
    ) -> impl Future<Output = StoreResult<Vec<(User, Option<i64>)>>> + Send;
    /// Stores `user` if its `revision` is the stored one. Returns the row as
    /// stored, with the next revision.
    ///
    /// Where it disables an owner of a galaxy while the other owner leaves,
    /// one of the two sees the other: the one who leaves is refused, or
    /// [`GalaxyRepo::ownerless_galaxies`], read after this, names the galaxy.
    fn update_user(&self, user: &User) -> impl Future<Output = StoreResult<User>> + Send;
    /// As [`UserRepo::update_user`], but never leaves the Hub with no enabled
    /// administrator: where the stored account is an enabled administrator,
    /// `user` is not, and no other enabled administrator exists, nothing is
    /// written and the answer is `StoreError::InUse`. The count and the write
    /// are one step, also against another such change made at the same time.
    fn update_user_keeping_an_admin(
        &self,
        user: &User,
    ) -> impl Future<Output = StoreResult<User>> + Send;
    /// Deletes the account if `revision` is the stored one, with its
    /// tokens, its run hooks (webhooks, C21: it does not succeed and leave
    /// one behind), sessions, content sessions, group memberships, identities,
    /// the device codes it decided and the access rules that name it. Fails with
    /// [`StoreError::InUse`] while a space, deployment, change or run
    /// refers to the account. Deleting an account that does not exist succeeds.
    ///
    /// The account leaves its galaxies in the same transaction, which moves
    /// their control revisions. The answer names, by name, the galaxies of
    /// which it was the last enabled account that held `owner` directly:
    /// they have no owner now (galaxies, GX-15).
    ///
    /// The offers of spaces that it made, and those made to it, end with it,
    /// each with its event.
    fn delete_user(
        &self,
        id: UserId,
        revision: i64,
    ) -> impl Future<Output = StoreResult<Vec<(GalaxyId, GalaxyName)>>> + Send;
    /// As [`UserRepo::delete_user`], but never leaves the Hub with no enabled
    /// administrator: where the stored account is an enabled administrator
    /// and no other enabled administrator exists, nothing is written and the
    /// answer is [`StoreError::LastAdministrator`]. The count and the delete
    /// are one step, also against another such change (or an update by
    /// `update_user_keeping_an_admin`) made at the same time.
    fn delete_user_keeping_an_admin(
        &self,
        id: UserId,
        revision: i64,
    ) -> impl Future<Output = StoreResult<Vec<(GalaxyId, GalaxyName)>>> + Send;
}

/// The roles (migration 39; §7 and §11 of the design of roles), the server
/// role of a group, and the access revision.
pub trait RoleRepo: Send + Sync {
    /// Every role this release can read: galaxy roles first, then server
    /// roles, then space roles, each by name. A role of a kind this release does not know is
    /// left out, and noted.
    fn list_roles(&self) -> impl Future<Output = StoreResult<Vec<RoleRow>>> + Send;
    fn role(
        &self,
        kind: RoleKind,
        key: &str,
    ) -> impl Future<Output = StoreResult<Option<RoleRow>>> + Send;
    fn role_by_name(
        &self,
        kind: RoleKind,
        name: &str,
    ) -> impl Future<Output = StoreResult<Option<RoleRow>>> + Send;
    /// What holds the role, and which roles name it. All zeros for a key
    /// that nothing holds.
    fn role_use(
        &self,
        kind: RoleKind,
        key: &str,
    ) -> impl Future<Output = StoreResult<RoleUse>> + Send;
    /// The groups that hold a server role, by group id.
    fn group_server_roles(
        &self,
    ) -> impl Future<Output = StoreResult<Vec<(GroupId, String)>>> + Send;
    /// The access revision: it moves with every change of a role, and of
    /// the server role of a group.
    fn access_revision(&self) -> impl Future<Output = StoreResult<i64>> + Send;

    /// Makes a role of the kind, which is neither locked nor seeded. The
    /// stored revision is 1. Refused with [`StoreError::TooMany`] when the
    /// kind holds [`crate::model::MAX_ROLES_PER_KIND`] roles, [`StoreError::NameTaken`]
    /// for a name of the kind, [`StoreError::Conflict`] for a key of the
    /// kind, [`StoreError::Invalid`] for a role that is locked or seeded or
    /// a space role with a reach, and [`StoreError::InUse`] when its reach,
    /// its every-space role or the space role it gives (a galaxy role) is
    /// no space role. The access revision moves by one.
    fn insert_role(&self, role: &RoleRow) -> impl Future<Output = StoreResult<Written>> + Send;
    /// Changes a role. `role.revision` is the revision read; the row is
    /// stored with the next one. A locked role is not changed, a seeded
    /// role keeps its name, and `locked` and `seeded` do not change. The
    /// other refusals are those of [`RoleRepo::insert_role`]. A change of a
    /// galaxy role moves the control revision of every galaxy where it is
    /// held (galaxies, GX-62).
    fn update_role(&self, role: &RoleRow) -> impl Future<Output = StoreResult<Written>> + Send;
    /// Deletes a role, and answers the new access revision and the tokens
    /// it revoked. A role that does not exist is already deleted: nothing
    /// moves. A seeded role is not deleted.
    ///
    /// A role that another role names (as its reach, as its every-space
    /// role, or as the space role that a galaxy role gives on the spaces
    /// of its galaxy) is refused with [`StoreError::InUse`], with
    /// `replace_with` and without it. A role that is held (by an account
    /// or a group, by a rule, or by a member of a galaxy) is refused with
    /// the same error, unless `replace_with` names another role of the
    /// kind: then what holds it holds the replacement from the same step.
    /// Members of galaxies that are moved so move the control revisions of
    /// their galaxies.
    ///
    /// The tokens whose scopes name the role are removed in the same
    /// transaction, with and without a replacement, the expired ones too.
    /// A refused delete removes none.
    fn delete_role(
        &self,
        kind: RoleKind,
        key: &str,
        revision: i64,
        replace_with: Option<&str>,
        now: Millis,
    ) -> impl Future<Output = StoreResult<DeletedRole>> + Send;
    /// The tokens that name the role and have not expired: by id, at most
    /// `limit` of them, and how many there are.
    fn tokens_of_role(
        &self,
        kind: RoleKind,
        key: &str,
        now: Millis,
        limit: u32,
    ) -> impl Future<Output = StoreResult<(Vec<Token>, u64)>> + Send;
    /// Gives a group a server role (a key and the revision read of the
    /// role), or none. `Written.revision` is the group's new revision.
    fn set_group_server_role(
        &self,
        group: GroupId,
        group_revision: i64,
        role: Option<(&str, i64)>,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Written>> + Send;
    /// Makes or changes a group, its members and its server role in one
    /// transaction: all of it is written, or none. The group's revision
    /// goes up by one (a new group keeps the one given), and the access
    /// revision when the role is written and the group is not a new one
    /// with no role. [`StoreError::NotFound`] if the group or the role
    /// does not exist, [`StoreError::Conflict`] if either was changed.
    fn write_group(
        &self,
        write: GroupWrite<'_>,
    ) -> impl Future<Output = StoreResult<GroupWritten>> + Send;
}

/// Groups, their members, and identities at sign-in providers.
pub trait GroupRepo: Send + Sync {
    fn insert_group(&self, group: &Group) -> impl Future<Output = StoreResult<()>> + Send;
    fn group(&self, id: GroupId) -> impl Future<Output = StoreResult<Option<Group>>> + Send;
    fn group_by_name(&self, name: &str) -> impl Future<Output = StoreResult<Option<Group>>> + Send;
    /// All groups, ordered by name.
    fn list_groups(&self) -> impl Future<Output = StoreResult<Vec<Group>>> + Send;
    fn update_group(&self, group: &Group) -> impl Future<Output = StoreResult<Group>> + Send;
    /// Deletes the group if `revision` is the stored one, with its
    /// memberships and the access rules that name it. Deleting a group that
    /// does not exist succeeds.
    ///
    /// The group leaves its galaxies in the same transaction, which moves
    /// their control revisions. The answer is that of
    /// [`UserRepo::delete_user`]. A group is no direct owner (GX-15), so it
    /// names no galaxy.
    fn delete_group(
        &self,
        id: GroupId,
        revision: i64,
    ) -> impl Future<Output = StoreResult<Vec<(GalaxyId, GalaxyName)>>> + Send;

    /// Makes the user a member. Does nothing if it is one.
    fn add_group_member(
        &self,
        group: GroupId,
        user: UserId,
        now: Millis,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Ends the membership. Does nothing if there is none.
    fn remove_group_member(
        &self,
        group: GroupId,
        user: UserId,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Makes `users` the members of the group, and nobody else.
    fn set_group_members(
        &self,
        group: GroupId,
        users: &[UserId],
        now: Millis,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// The members of a group, ordered by name.
    fn list_group_members(
        &self,
        group: GroupId,
    ) -> impl Future<Output = StoreResult<Vec<User>>> + Send;
    /// The groups a user is a member of, ordered by name.
    fn list_groups_of_user(
        &self,
        user: UserId,
    ) -> impl Future<Output = StoreResult<Vec<Group>>> + Send;
    /// Makes the user a member of exactly `groups` among the groups whose
    /// source is `source`. Memberships of groups with another source are
    /// not touched. `identity` is the one of the sign-in that says so.
    /// [`StoreError::Conflict`] if it is no longer the user's at `source`,
    /// or if one of `groups` does not exist or has another source; then
    /// nothing changes.
    fn set_groups_of_user_from(
        &self,
        user: UserId,
        source: &str,
        identity: IdentityId,
        groups: &[GroupId],
        now: Millis,
    ) -> impl Future<Output = StoreResult<()>> + Send;

    fn insert_identity(&self, identity: &Identity) -> impl Future<Output = StoreResult<()>> + Send;
    fn identity_by_subject(
        &self,
        provider: &str,
        subject: &str,
    ) -> impl Future<Output = StoreResult<Option<Identity>>> + Send;
    /// The identities of a user, oldest first.
    fn list_identities(
        &self,
        user: UserId,
    ) -> impl Future<Output = StoreResult<Vec<Identity>>> + Send;
    /// Removes an identity. When it was the user's last of its provider, the
    /// user's memberships of the groups whose source is that provider go
    /// with it, in one step: no later sign-in could correct them. Answers
    /// the names of the groups left, in order. Does nothing if the identity
    /// does not exist.
    fn delete_identity(
        &self,
        id: IdentityId,
    ) -> impl Future<Output = StoreResult<Vec<String>>> + Send;
}

/// What is recorded about sign-in providers, and the device codes of the
/// CLI's sign-in through the browser.
pub trait ProviderRepo: Send + Sync {
    fn provider_record(
        &self,
        provider_id: &str,
    ) -> impl Future<Output = StoreResult<Option<ProviderRecord>>> + Send;
    /// Records the issuer of a provider if none is recorded for its id,
    /// and returns what is recorded: of several callers at once, all get
    /// the same row. The issuer in the answer is the first one recorded,
    /// which need not be the one given.
    fn record_provider(
        &self,
        provider_id: &str,
        issuer: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<ProviderRecord>> + Send;
    /// All records, ordered by provider id.
    fn list_provider_records(
        &self,
    ) -> impl Future<Output = StoreResult<Vec<ProviderRecord>>> + Send;

    /// Stores a device code. [`StoreError::NameTaken`] if one of its two
    /// hashes is stored already under another id.
    fn insert_device_code(&self, code: &DeviceCode)
    -> impl Future<Output = StoreResult<()>> + Send;
    fn device_code(
        &self,
        id: DeviceCodeId,
    ) -> impl Future<Output = StoreResult<Option<DeviceCode>>> + Send;
    fn device_code_by_user_code(
        &self,
        user_code_hash: &str,
    ) -> impl Future<Output = StoreResult<Option<DeviceCode>>> + Send;
    /// Stores a device code if the limits allow it, in one step: of
    /// several callers at the same moment, no more are stored than the
    /// limits allow. Counted are the codes with the same `client_net`
    /// created at or after `limit.since`, whatever became of them, the
    /// codes with the same `client_net` that are pending and not expired
    /// at `now`, and such codes of everyone.
    ///
    /// When everyone's pending codes have reached `limit.max_pending`,
    /// the new code is stored all the same and others make room: the
    /// oldest pending code of the `client_net` that has the most pending
    /// expires at `now`, and of several with as many, of the one whose
    /// oldest code is the oldest. So whoever holds many places loses
    /// them first, and cannot keep a newcomer out. A code that expired
    /// this way is polled and deleted like any expired code, and still
    /// counts for its network's starts.
    /// [`StoreError::NameTaken`] as for [`ProviderRepo::insert_device_code`].
    fn start_device_code(
        &self,
        code: &DeviceCode,
        now: Millis,
        limit: DeviceStartLimit,
    ) -> impl Future<Output = StoreResult<DeviceStart>> + Send;
    /// Decides a pending code that has not expired: approves it with the
    /// scopes granted, or denies it, for `user`. Returns the row as
    /// stored. Of several callers exactly one decides; the others, and a
    /// caller with an unknown, decided or expired code, get `None`.
    /// `signed_in_at` is the approver's recent sign-in, if any
    /// ([`DeviceCode::signed_in_at`]); a denial stores none.
    fn decide_device_code(
        &self,
        id: DeviceCodeId,
        user: UserId,
        approved_scopes: Option<&[String]>,
        signed_in_at: Option<Millis>,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Option<DeviceCode>>> + Send;
    /// One poll with a device code, in one step. A poll sooner than
    /// `min_interval` after the one before is [`DevicePoll::TooSoon`],
    /// whatever the state. An approved code is marked used and returned,
    /// to exactly one caller.
    fn poll_device_code(
        &self,
        device_code_hash: &str,
        now: Millis,
        min_interval: Millis,
    ) -> impl Future<Output = StoreResult<DevicePoll>> + Send;
    /// Deletes the codes of `user` that were approved and not yet taken by
    /// a poll: an approval that has not become a token. Pending codes
    /// have no user, and a used code has become a token already. Returns
    /// how many.
    fn delete_approved_device_codes_of_user(
        &self,
        user: UserId,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
    /// Deletes device codes that expired at or before `now`. Returns how
    /// many.
    fn delete_expired_device_codes(
        &self,
        now: Millis,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
}

/// API tokens and the throttling of sign-ins.
pub trait TokenRepo: Send + Sync {
    /// Stores a token. Every role that an entry of its scopes names must be
    /// a role of that kind, or nothing is written
    /// ([`StoreError::NotFound`]); no delete of the role comes between this
    /// check and the write.
    fn insert_token(&self, token: &Token) -> impl Future<Output = StoreResult<()>> + Send;
    fn token(&self, id: TokenId) -> impl Future<Output = StoreResult<Option<Token>>> + Send;
    fn token_by_hash(&self, hash: &str) -> impl Future<Output = StoreResult<Option<Token>>> + Send;
    /// The tokens of one user, or of all, oldest first.
    fn list_tokens(
        &self,
        user: Option<UserId>,
    ) -> impl Future<Output = StoreResult<Vec<Token>>> + Send;
    /// Records that the token was used at `now`. The time never moves back.
    /// The revision stays: a use is not a change to wait for.
    fn touch_token(&self, id: TokenId, now: Millis)
    -> impl Future<Output = StoreResult<()>> + Send;
    /// Does nothing if the token does not exist.
    fn delete_token(&self, id: TokenId) -> impl Future<Output = StoreResult<()>> + Send;
    /// Deletes every token of the user, change tokens too, and every run
    /// hook the user made, in one transaction (webhooks, C21): a run hook
    /// is a token of its creator, and ends wherever the person's tokens
    /// are revoked. Answers how many tokens went and the hooks, as they
    /// were, for their events and for `--reset-password`'s list. Push
    /// hooks are not credentials of their creator and stay.
    fn delete_credentials_of_user(
        &self,
        user: UserId,
    ) -> impl Future<Output = StoreResult<DeletedCredentials>> + Send;
    /// Whether `hash` is the hash of a token of Posit Connect's form that
    /// is stored, in any state, or was: revoked, purged after its expiry,
    /// or deleted with its user.
    fn connect_key_known(&self, hash: &str) -> impl Future<Output = StoreResult<bool>> + Send;
    /// Deletes tokens that expired at or before `now`, except those of the
    /// dashboard, whose rows go with their session (DB-27 (1)): a followed
    /// stream holds a token past its expiry. Returns how many.
    fn delete_expired_tokens(&self, now: Millis) -> impl Future<Output = StoreResult<u64>> + Send;

    fn login_attempt(
        &self,
        user_name: &str,
        client_addr: IpAddr,
    ) -> impl Future<Output = StoreResult<Option<LoginAttempt>>> + Send;
    /// Stores the count for its name and address. `revision` is the one
    /// read, or 0 if no row was read; if the stored row has another, the
    /// result is [`StoreError::Conflict`], and the caller reads again and
    /// counts again, so that no failure is lost. Returns the row as stored.
    fn put_login_attempt(
        &self,
        attempt: &LoginAttempt,
    ) -> impl Future<Output = StoreResult<LoginAttempt>> + Send;
    /// Counts one sign-in attempt for the name and address and says
    /// whether it may go on, in one step: of any number of attempts made at
    /// the same moment, no more pass than the policy allows. An attempt is
    /// refused, and not counted, while the row has used its free failures
    /// and `now` is before its `next_allowed_at`. An allowed attempt adds
    /// one to `failures` and sets `next_allowed_at` to `now` plus the
    /// policy's delay for the new count. The caller clears the count when
    /// the attempt turns out to be a success.
    fn reserve_login_attempt(
        &self,
        user_name: &str,
        client_addr: IpAddr,
        now: Millis,
        policy: AttemptPolicy,
    ) -> impl Future<Output = StoreResult<LoginReservation>> + Send;
    /// Clears the count. Does nothing if there is none.
    fn delete_login_attempt(
        &self,
        user_name: &str,
        client_addr: IpAddr,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Deletes counts whose `next_allowed_at` is at or before `now`. Returns
    /// how many.
    fn delete_passed_login_attempts(
        &self,
        now: Millis,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
}

/// Sign-in sessions, content sessions and the codes that make them.
pub trait SessionRepo: Send + Sync {
    fn insert_session(&self, session: &Session) -> impl Future<Output = StoreResult<()>> + Send;
    fn session(&self, id: SessionId) -> impl Future<Output = StoreResult<Option<Session>>> + Send;
    /// Lists this user's sessions, newest first, with a stable id tie-breaker.
    fn sessions_of_user(
        &self,
        user: UserId,
    ) -> impl Future<Output = StoreResult<Vec<Session>>> + Send;
    fn session_by_hash(
        &self,
        value_hash: &str,
    ) -> impl Future<Output = StoreResult<Option<Session>>> + Send;
    /// Records a use of the session and its new expiry. `last_seen_at`
    /// never moves back. The revision stays.
    fn touch_session(
        &self,
        id: SessionId,
        last_seen_at: Millis,
        expires_at: Millis,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Records that the person of this session proved who they are at
    /// `at` (the password checked, or a provider asked again): the
    /// session's `signed_in_at` moves forward to it, never back. The
    /// session, its tokens and its revision stay. `false` when the user
    /// has no such session.
    fn prove_session(
        &self,
        id: SessionId,
        user: UserId,
        at: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// Deletes a session with its content sessions and codes. Does nothing
    /// if it does not exist.
    fn delete_session(&self, id: SessionId) -> impl Future<Output = StoreResult<()>> + Send;
    /// Deletes the sessions of a user, except `keep`, with their content
    /// sessions and codes. Returns how many sessions.
    fn delete_sessions_of_user(
        &self,
        user: UserId,
        keep: Option<SessionId>,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
    /// Deletes sessions that expired at or before `now`, with their content
    /// sessions and codes. Returns how many sessions.
    fn delete_expired_sessions(&self, now: Millis)
    -> impl Future<Output = StoreResult<u64>> + Send;

    fn insert_content_session(
        &self,
        session: &ContentSession,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    fn content_session_by_hash(
        &self,
        value_hash: &str,
    ) -> impl Future<Output = StoreResult<Option<ContentSession>>> + Send;
    /// A content session by its id, for the identity token presented on a
    /// Hub socket.
    fn content_session(
        &self,
        id: crate::model::ContentSessionId,
    ) -> impl Future<Output = StoreResult<Option<ContentSession>>> + Send;
    /// Ends every content session of a space, for a change of its access.
    /// Returns how many.
    fn delete_content_sessions_of_space(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
    /// Deletes content sessions that expired at or before `now`. Returns
    /// how many.
    fn delete_expired_content_sessions(
        &self,
        now: Millis,
    ) -> impl Future<Output = StoreResult<u64>> + Send;

    fn insert_auth_code(&self, code: &AuthCode) -> impl Future<Output = StoreResult<()>> + Send;
    fn auth_code_by_hash(
        &self,
        code_hash: &str,
    ) -> impl Future<Output = StoreResult<Option<AuthCode>>> + Send;
    /// Uses the code: marks it used at `now` if it exists, is unused and
    /// has not expired, and returns it. Of several callers exactly one gets
    /// the code; the others, and a caller with an unknown, used or expired
    /// code, get `None`.
    fn use_auth_code(
        &self,
        code_hash: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Option<AuthCode>>> + Send;
    /// Deletes codes that expired at or before `now`, used or not. Returns
    /// how many.
    fn delete_expired_auth_codes(
        &self,
        now: Millis,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
}

/// The most unused codes of the dashboard's exchange a session holds; a
/// new one makes the oldest go (DB-25 (6)).
pub const MAX_UNUSED_DASHBOARD_CODES: i64 = 10;

/// The dashboard's token (design §4): the codes of its exchange and the
/// binding of each token to a sign-in session. A token itself is a row of
/// `tokens` of the form `dashboard`. Deleting a session deletes its codes,
/// its bindings and their tokens (see [`SessionRepo::delete_session`]).
pub trait DashboardRepo: Send + Sync {
    fn insert_dashboard_code(
        &self,
        code: &DashboardCode,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Uses the code: marks it used at `now` if it exists, is unused and
    /// has not expired, and returns it. Of several callers exactly one gets
    /// the code.
    fn use_dashboard_code(
        &self,
        code_hash: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Option<DashboardCode>>> + Send;
    /// Stores `token`, bound to `session`. With `replaces`, in one step
    /// first marks that token replaced at `now`, only if it is bound to the
    /// same session and not yet replaced; if it is not, stores nothing and
    /// answers [`DashboardIssue::NotCurrent`].
    fn issue_dashboard_token(
        &self,
        token: &Token,
        session: SessionId,
        replaces: Option<TokenId>,
        now: Millis,
    ) -> impl Future<Output = StoreResult<DashboardIssue>> + Send;
    fn dashboard_binding(
        &self,
        token: TokenId,
    ) -> impl Future<Output = StoreResult<Option<DashboardBinding>>> + Send;
    /// Deletes every dashboard token of the session, replaced or not, with
    /// its binding. Returns how many tokens.
    fn end_dashboard_tokens(
        &self,
        session: SessionId,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
    /// Deletes codes that expired at or before `now`, and bindings whose
    /// token is gone. Returns how many rows.
    fn delete_expired_dashboard(
        &self,
        now: Millis,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
}

/// Reviews (design §5). Deleting a session deletes its reviews (see
/// [`SessionRepo::delete_session`]).
pub trait ReviewRepo: Send + Sync {
    /// Stores the review, unless its session already has `max_waiting`
    /// reviews that wait (unused and not expired at `now`). Returns whether
    /// it was stored.
    fn insert_review(
        &self,
        review: &Review,
        max_waiting: i64,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    fn review(&self, id: &str) -> impl Future<Output = StoreResult<Option<Review>>> + Send;
    /// Uses the review: marks it used at `now` if it exists, belongs to
    /// `session`, is unused and has not expired, and returns it. Of several
    /// callers exactly one gets it.
    fn use_review(
        &self,
        id: &str,
        session: SessionId,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Option<Review>>> + Send;
    /// Records how a used review ended, and empties its changes: a secret's
    /// sealed value does not stay in the row.
    fn finish_review(
        &self,
        id: &str,
        outcome: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Records that the person proved who they are again for the review
    /// `id` at `now`: only for a review that waits, of this session and this
    /// user. Not a sign-in of the session (DB-5). Returns whether it was
    /// recorded.
    fn prove_review(
        &self,
        id: &str,
        session: SessionId,
        user: UserId,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// When the proof of the review `id` was made, if it was made for this
    /// session and this user.
    fn review_proof(
        &self,
        id: &str,
        session: SessionId,
        user: UserId,
    ) -> impl Future<Output = StoreResult<Option<Millis>>> + Send;
    /// Empties the changes of reviews that ran out unused at or before
    /// `now`, so a sealed value does not outlive its review (DB-26 (6)).
    /// Returns how many.
    fn empty_expired_reviews(&self, now: Millis) -> impl Future<Output = StoreResult<u64>> + Send;
    /// Empties the changes of reviews that were used and have no outcome:
    /// a Hub that stopped meanwhile leaves a sealed value in such a row
    /// (DB-28). A Hub that is making one holds its changes in memory, so
    /// this takes nothing from it. Returns how many.
    fn empty_running_reviews(&self) -> impl Future<Output = StoreResult<u64>> + Send;
    /// Deletes reviews that expired at or before `before`. Returns how many.
    fn delete_expired_reviews(
        &self,
        before: Millis,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
}

/// Foreign bundles a space holds (stage 3b). The files are the caller's;
/// these are their rows.
pub trait ForeignBundleRepo: Send + Sync {
    /// Stores a held bundle of the space, in one step. It replaces the
    /// bundles of the space that the same person uploaded, except those
    /// named in `keep` (which a deployment not yet over needs); the
    /// bundles of others stay. Returns the ones replaced, oldest first,
    /// whose files the caller deletes. A repeat of the same put replaces
    /// nothing. The space's `updated_at` becomes the upload's time if that
    /// is later, so that the space remembers its last upload after the
    /// bundle is gone; its revision stays.
    /// [`StoreError::NotFound`] if the space does not exist;
    /// [`StoreError::InProgress`] if the space would then hold more than
    /// `max` bundles, and nothing is changed.
    fn put_foreign_bundle(
        &self,
        bundle: &ForeignBundle,
        keep: &[ForeignBundleId],
        max: usize,
    ) -> impl Future<Output = StoreResult<Vec<ForeignBundle>>> + Send;
    fn foreign_bundle(
        &self,
        id: ForeignBundleId,
    ) -> impl Future<Output = StoreResult<Option<ForeignBundle>>> + Send;
    /// The bundles the space holds, oldest first.
    fn held_foreign_bundles(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Vec<ForeignBundle>>> + Send;
    /// Every held bundle, by id.
    fn list_foreign_bundles(&self) -> impl Future<Output = StoreResult<Vec<ForeignBundle>>> + Send;
    /// Removes the row. Returns whether it existed.
    fn delete_foreign_bundle(
        &self,
        id: ForeignBundleId,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
}

/// The generation of a space's Cargo caches (RS-22 and §8 of the design of
/// Rust applications). What a build may reuse is of one generation; emptying
/// the cache starts the next. No write here moves a revision of the space.
pub trait CargoCacheRepo: Send + Sync {
    /// The generation a space is at: 0 until its cache is first emptied, and
    /// for a space that does not exist.
    fn cargo_cache_generation(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
    /// Starts the next generation and answers it. Two calls at once answer
    /// two numbers. [`StoreError::NotFound`] if the space does not exist.
    fn next_cargo_cache_generation(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
}

/// A stored generation, which the schema keeps above 0.
pub(crate) fn cargo_generation(stored: i64) -> StoreResult<u64> {
    u64::try_from(stored)
        .map_err(|_| StoreError::Unavailable(format!("a generation of Cargo caches is {stored}")))
}

/// Values the Hub makes for spaces (EL-14 of the design of Elixir
/// applications). They are none of the space's secrets: no write here moves
/// a revision of the space or of its secrets, and no method of the secrets
/// answers with one. They go with the space, and there is no other way to
/// delete one.
pub trait GeneratedRepo: Send + Sync {
    /// The values of a space, by name.
    fn generated_values(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Vec<GeneratedValue>>> + Send;
    /// Stores a value unless the space has one of that name; the stored one
    /// is never replaced. Returns whether it stored it. Two nodes may make
    /// a value at once, so the caller uses what
    /// [`GeneratedRepo::generated_values`] answers afterwards, not what it
    /// made. [`StoreError::NotFound`] if the space does not exist.
    fn insert_generated_value_if_absent(
        &self,
        value: &GeneratedValue,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// Every value of every space, for re-sealing under a new key.
    fn list_all_generated_values(
        &self,
    ) -> impl Future<Output = StoreResult<Vec<GeneratedValue>>> + Send;
    /// Replaces a sealed value, the same value under a new key, if it is
    /// still sealed with `old_key_id`. Nothing else of the row changes.
    /// Returns whether it did.
    fn reseal_generated_value(
        &self,
        space: SpaceId,
        name: &str,
        old_key_id: &str,
        key_id: &str,
        ciphertext: &[u8],
    ) -> impl Future<Output = StoreResult<bool>> + Send;
}

/// Spaces.
pub trait SpaceRepo: Send + Sync {
    /// Inserts the space with its generated address, which is primary.
    /// Fails with [`StoreError::NameTaken`] when the name is the name or an
    /// alias of another space, and with [`StoreError::AddressTaken`] when it
    /// begins with a galaxy's name and `--` (galaxies, GX-77). A space with an external name gets the next
    /// external number, which is never given again; it fails with
    /// [`StoreError::ExternalNameTaken`] when its owner has a space with
    /// the same non-empty external name. A space inserted with an active
    /// version is refused with [`StoreError::NotFound`], and nothing is
    /// stored: a version refers to its space, so it cannot be stored yet.
    /// The owner is an account ([`StoreError::Invalid`] otherwise): a space
    /// of a galaxy is made with [`GalaxyRepo::insert_space_in_galaxy`].
    fn insert_space(&self, space: &Space) -> impl Future<Output = StoreResult<()>> + Send;
    fn space(&self, id: SpaceId) -> impl Future<Output = StoreResult<Option<Space>>> + Send;
    fn space_by_name(&self, name: &str) -> impl Future<Output = StoreResult<Option<Space>>> + Send;
    /// All spaces, ordered by name.
    fn list_spaces(&self) -> impl Future<Output = StoreResult<Vec<Space>>> + Send;
    /// The name of a galaxy; `None` when there is no such galaxy.
    fn galaxy_name(&self, id: GalaxyId)
    -> impl Future<Output = StoreResult<Option<String>>> + Send;
    /// Stores `space` if its `revision` is the stored one. A write that
    /// changes the active version to one that is not a stored version of
    /// the space is refused with [`StoreError::NotFound`], checked in the
    /// same transaction, and nothing is stored. Returns the space as
    /// stored.
    fn update_space(&self, space: &Space) -> impl Future<Output = StoreResult<Space>> + Send;
    /// Deletes the space and its addresses if `revision` is the stored one.
    /// Deleting a space that does not exist succeeds, so that the delete is safe to repeat.
    /// [`StoreError::Invalid`], and nothing deleted, when the space holds a
    /// container-side id: such a space is deleted only by
    /// [`RemainsRepo::delete_space_leaving`] (C132(1)). The deployer always
    /// uses that one; this one answers [`StoreError::InUse`] while a rule of
    /// the space is left, a bound one too, which no list of rules removes.
    fn delete_space(
        &self,
        id: SpaceId,
        revision: i64,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Deletes the space if `revision` is the stored one, with its
    /// addresses, access rules, secrets, content sessions, codes, deployments, changes,
    /// versions, bundles and private environments. Events are kept.
    /// Deleting a space that does not exist succeeds.
    ///
    /// [`StoreError::Invalid`], and nothing deleted, when the space holds a
    /// container-side id, as for [`SpaceRepo::delete_space`].
    ///
    /// Both deletions keep the space's rows of rebuilds, with its name as
    /// it was; in a running rebuild, a row still waiting or deploying
    /// becomes `skipped` with [`crate::model::REBUILD_SPACE_DELETED`].
    fn delete_space_cascade(
        &self,
        id: SpaceId,
        revision: i64,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// The space's container-side id on a `podman` backend (stage 4.3,
    /// C76, C125(1)), if it has one: while the space exists, and after its
    /// row is deleted for as long as the id is being released, so that the
    /// removal of its trees can check what the id owns (C122(7)).
    /// [`StoreError::NotFound`] when the space does not exist and holds no
    /// id being released.
    fn container_uid(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Option<u32>>> + Send;
    /// Gives the space a container-side id from `first` to `last`, both
    /// included, and returns it: the space's own when it has one already
    /// and it lies in the range; otherwise the lowest id of the range that
    /// is neither in use nor being released. `None`, and nothing written,
    /// when every id of the range is held. Two allocations at once for two
    /// spaces give two ids, and two for one space give the same id.
    /// [`StoreError::NotFound`] when the space does not exist;
    /// [`StoreError::Invalid`] when `first` is greater than `last`, or
    /// when the space's own id lies outside the range (C125(2)): the
    /// message names the space and its id, which is never given again
    /// under another range.
    fn allocate_container_uid(
        &self,
        space: SpaceId,
        first: u32,
        last: u32,
    ) -> impl Future<Output = StoreResult<Option<u32>>> + Send;
    /// Every container-side id held, in use or being released, by id: for
    /// the kind's check at start (C125(2)) and for `check`.
    fn container_uids(&self) -> impl Future<Output = StoreResult<Vec<StoredUid>>> + Send;
}

/// The addresses of spaces. A space gets its generated address, which is its
/// name, when it is inserted, and loses every address when it is deleted.
pub trait AddressRepo: Send + Sync {
    /// The addresses of a space: the generated one first, then the aliases
    /// and domains by value.
    fn addresses_of_space(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Vec<Address>>> + Send;
    fn address(&self, id: AddressId) -> impl Future<Output = StoreResult<Option<Address>>> + Send;
    /// The address with this value, of whatever space.
    fn address_by_value(
        &self,
        value: &str,
    ) -> impl Future<Output = StoreResult<Option<Address>>> + Send;
    /// Adds an alias or a custom domain, unless the space then had more
    /// than `limit` addresses of that kind. The count and the insert are
    /// one step, so that requests at one moment cannot pass the limit
    /// together. Fails with [`StoreError::NameTaken`] when the value is an
    /// address already, of this space or another, with
    /// [`StoreError::AddressTaken`] for an alias that begins with a
    /// galaxy's name and `--` (galaxies, GX-77), and with
    /// [`StoreError::NotFound`] when the space does not exist. The address
    /// must be an alias or a domain that is not primary.
    fn insert_address(
        &self,
        alias: &Address,
        limit: u32,
    ) -> impl Future<Output = StoreResult<AddressAdded>> + Send;
    /// Removes an alias or a domain of the space, with the content sessions
    /// and codes issued for it, and returns it. If it was the primary
    /// address, the generated address is primary again. `None` when the
    /// space has no such alias or domain; the generated address is never
    /// removed.
    fn delete_address(
        &self,
        space: SpaceId,
        value: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Option<Address>>> + Send;
    /// Makes one address of the space the primary one and returns it.
    /// `None` when the space has no such address.
    fn set_primary_address(
        &self,
        space: SpaceId,
        value: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Option<Address>>> + Send;
}

/// Access rules and secrets of spaces.
pub trait AccessRepo: Send + Sync {
    /// Writes a space's row as [`SpaceRepo::update_space`] does, replaces
    /// its access rules and ends every content session of it, in one
    /// transaction: all of it is written, or none. `space.revision` is the
    /// revision read; the answer is the row as stored. Every rule must be
    /// of the space ([`StoreError::Conflict`]), and the space role it names
    /// must exist ([`StoreError::NotFound`]).
    ///
    /// A rule that is bound to a galaxy stays, but for the principals of
    /// `end_bound`, and but for a principal that `rules` names: its rule is
    /// the one named then, which is not bound (galaxies, DL-12). A rule in
    /// `rules` that is bound itself is refused ([`StoreError::Invalid`]).
    fn write_access(
        &self,
        space: &Space,
        rules: &[AccessRule],
        end_bound: &[Principal],
    ) -> impl Future<Output = StoreResult<Space>> + Send;
    /// The rules of a space: users first, then groups, each by id.
    fn list_access_rules(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Vec<AccessRule>>> + Send;
    /// The rules of all spaces that name the user or a group the user is a
    /// member of, ordered by space.
    fn list_access_rules_of_user(
        &self,
        user: UserId,
    ) -> impl Future<Output = StoreResult<Vec<AccessRule>>> + Send;
    /// Gives the rule's principal the rule's role in its space, replacing
    /// the role the principal had. A rule that was bound to a galaxy is not
    /// bound afterwards.
    fn put_access_rule(&self, rule: &AccessRule) -> impl Future<Output = StoreResult<()>> + Send;
    /// Does nothing if the principal has no rule in the space.
    fn delete_access_rule(
        &self,
        space: SpaceId,
        principal: Principal,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Makes `rules` the rules of the space, and no others. A rule of
    /// another space is a [`StoreError::Conflict`].
    fn replace_access_rules(
        &self,
        space: SpaceId,
        rules: &[AccessRule],
    ) -> impl Future<Output = StoreResult<()>> + Send;

    fn secret(
        &self,
        space: SpaceId,
        name: &str,
    ) -> impl Future<Output = StoreResult<Option<Secret>>> + Send;
    /// The secrets of a space, ordered by name.
    fn list_secrets(&self, space: SpaceId)
    -> impl Future<Output = StoreResult<Vec<Secret>>> + Send;
    /// Sets or deletes one secret and raises the space's `secrets_revision`
    /// and `revision`, together. Returns the new `secrets_revision`.
    /// [`StoreError::NotFound`] if the space, or the secret to delete, does
    /// not exist; then nothing changes.
    fn change_secret(
        &self,
        space: SpaceId,
        change: &SecretChange,
        now: Millis,
    ) -> impl Future<Output = StoreResult<i64>> + Send;
    /// [`AccessRepo::change_secret`] that also requires the secret to be
    /// there (`present`) or not to be there, as the **same transaction**
    /// finds it: [`StoreError::Conflict`] and nothing changed otherwise
    /// (DB-28 (2)).
    fn change_secret_if(
        &self,
        space: SpaceId,
        change: &SecretChange,
        present: bool,
        now: Millis,
    ) -> impl Future<Output = StoreResult<i64>> + Send;
    /// Applies several changes as one, as [`AccessRepo::change_secret`]
    /// does one, raising each revision once (stage 3b). Deleting a secret
    /// that is not set is no error.
    fn change_secrets(
        &self,
        space: SpaceId,
        changes: &[SecretChange],
        now: Millis,
    ) -> impl Future<Output = StoreResult<i64>> + Send;
}

/// Bundles, deployments, changes and versions.
pub trait DeploymentRepo: Send + Sync {
    /// Stores a bundle. [`StoreError::NameTaken`] if the space already has
    /// a bundle with the content hash under another id.
    fn insert_bundle(&self, bundle: &Bundle) -> impl Future<Output = StoreResult<()>> + Send;
    fn bundle(&self, id: BundleId) -> impl Future<Output = StoreResult<Option<Bundle>>> + Send;
    fn bundle_by_hash(
        &self,
        space: SpaceId,
        content_hash: &str,
    ) -> impl Future<Output = StoreResult<Option<Bundle>>> + Send;
    /// The bundles of a space, newest first.
    fn list_bundles(&self, space: SpaceId)
    -> impl Future<Output = StoreResult<Vec<Bundle>>> + Send;
    /// Deletes a bundle. [`StoreError::InUse`] while a version or
    /// deployment refers to it. Does nothing if it does not exist.
    fn delete_bundle(&self, id: BundleId) -> impl Future<Output = StoreResult<()>> + Send;

    /// Takes the deploy lock of the deployment's space by storing the
    /// deployment. This is the only way to create a deployment. A space has
    /// at most one deployment that is not over; if it has one,
    /// the result is [`StoreError::InProgress`] and nothing is stored. Of
    /// several callers at once exactly one succeeds. The lock is given up
    /// by moving the deployment to a state that ends it. Safe to repeat.
    fn lock_space(&self, deployment: &Deployment) -> impl Future<Output = StoreResult<()>> + Send;
    fn deployment(
        &self,
        id: DeploymentId,
    ) -> impl Future<Output = StoreResult<Option<Deployment>>> + Send;
    /// Deployments of a space, newest first, older than `before`, at most
    /// `limit`.
    fn list_deployments(
        &self,
        space: SpaceId,
        before: Option<DeploymentId>,
        limit: u32,
    ) -> impl Future<Output = StoreResult<Vec<Deployment>>> + Send;
    /// Deployments of all spaces that are not over, oldest first. At start
    /// the Hub marks them as interrupted.
    fn list_unfinished_deployments(
        &self,
    ) -> impl Future<Output = StoreResult<Vec<Deployment>>> + Send;
    /// The deployments stored with the member `node` that are `failed`
    /// with `deploy.interrupted`, oldest first: what a cleaning after
    /// that member, a join or a recovery ended in its place. The
    /// janitor asks it to find the ends it still owes (stage 5,
    /// C125(2)).
    fn interrupted_deployments_of(
        &self,
        node: &NodeId,
    ) -> impl Future<Output = StoreResult<Vec<Deployment>>> + Send;
    /// Stores the deployment's state, error, version, bundle and finishing
    /// time if
    /// its `revision` is the stored one and the stored state is
    /// `expected`. Otherwise [`StoreError::Conflict`]. Returns the row as
    /// stored.
    fn update_deployment(
        &self,
        deployment: &Deployment,
        expected: DeploymentState,
    ) -> impl Future<Output = StoreResult<Deployment>> + Send;

    /// [`DeploymentRepo::update_deployment`], and, in the same transaction,
    /// when the new state is `succeeded` or `failed`: one outbox row for the
    /// space's notification, if it has one that is not suspended and wants
    /// this end (webhooks, C14, C15). The body is made from the deployment
    /// as stored and from `notify`. Answers the rows dropped to make room.
    fn end_deployment(
        &self,
        deployment: &Deployment,
        expected: DeploymentState,
        notify: &NotifyFacts,
    ) -> impl Future<Output = StoreResult<DeploymentEnd>> + Send;
    /// [`DeploymentRepo::update_deployment_proving`] with the notification
    /// of [`DeploymentRepo::end_deployment`], all in one transaction.
    fn end_deployment_proving(
        &self,
        deployment: &Deployment,
        expected: DeploymentState,
        proves: &crate::model::Proves<'_>,
        notify: &NotifyFacts,
    ) -> impl Future<Output = StoreResult<DeploymentEnd>> + Send;

    /// Under the space's lock, so that a move of the space to another owner
    /// sees the change or comes before it.
    fn insert_change(&self, change: &Change) -> impl Future<Output = StoreResult<()>> + Send;
    fn change(&self, id: ChangeId) -> impl Future<Output = StoreResult<Option<Change>>> + Send;
    /// Changes of a space, newest first, older than `before`, at most
    /// `limit`.
    fn list_changes(
        &self,
        space: SpaceId,
        before: Option<ChangeId>,
        limit: u32,
    ) -> impl Future<Output = StoreResult<Vec<Change>>> + Send;
    /// Changes of all spaces that are not over, oldest first.
    fn list_unfinished_changes(&self) -> impl Future<Output = StoreResult<Vec<Change>>> + Send;
    /// As [`DeploymentRepo::update_deployment`], for a change's state,
    /// error and finishing time.
    fn update_change(
        &self,
        change: &Change,
        expected: ChangeState,
    ) -> impl Future<Output = StoreResult<Change>> + Send;

    /// Stores a version under the next number of its space: one more than
    /// the highest stored, starting at 1. The `number` given is not used.
    /// Versions inserted at once get distinct numbers. Returns the row as
    /// stored. Safe to repeat: the repeat returns the number given the
    /// first time.
    fn insert_version(
        &self,
        version: &Version,
    ) -> impl Future<Output = StoreResult<Version>> + Send;
    fn version(&self, id: VersionId) -> impl Future<Output = StoreResult<Option<Version>>> + Send;
    fn version_by_number(
        &self,
        space: SpaceId,
        number: i64,
    ) -> impl Future<Output = StoreResult<Option<Version>>> + Send;
    /// The spaces whose active version is a program that its publisher
    /// uploaded and a Hub checked, by name: one read of the database,
    /// whatever the number of spaces. A plan of a later release that this
    /// one cannot read is not among them.
    fn list_serving_uploaded(
        &self,
    ) -> impl Future<Output = StoreResult<Vec<ServesUploaded>>> + Send;
    /// The environment each space's active version runs from, by the
    /// space's name; a space without one is not among them. One read of the
    /// database, whatever the number of spaces.
    fn list_served_trees(&self) -> impl Future<Output = StoreResult<Vec<ServedTree>>> + Send;
    /// The deployment that made the version: the first that names it.
    /// `None` when no deployment names it any more.
    fn deployment_of_version(
        &self,
        version: VersionId,
    ) -> impl Future<Output = StoreResult<Option<Deployment>>> + Send;
    /// Whether the rows show that the migration of the version succeeded
    /// (EL5): the version is the active one of its space, a deployment that
    /// succeeded names it, or its run of the trigger `migrate` succeeded.
    fn migration_succeeded(
        &self,
        version: VersionId,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// The versions of a space, newest first.
    fn list_versions(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Vec<Version>>> + Send;
    /// [`DeploymentRepo::update_deployment`], and, in the same transaction,
    /// when the new state is `succeeded`: the tree the deployment ran from
    /// is the environment's *proved* tree (C149). When that replaces another
    /// proved tree, the minimum (`wanted`) of the other spaces that use the
    /// environment is raised, so that they follow it. The earlier proved
    /// tree stays held, never an old tree to remove, while it is the last
    /// proved one.
    fn update_deployment_proving(
        &self,
        deployment: &Deployment,
        expected: DeploymentState,
        proves: &crate::model::Proves<'_>,
    ) -> impl Future<Output = StoreResult<Deployment>> + Send;
    /// Deletes a version, and clears it from the deployments that produced
    /// it. [`StoreError::InUse`] if it is the active version of its space,
    /// or if the owner of the space is not known: whoever clears up keeps the
    /// version then, as an active one, and tries again without an error.
    /// Does nothing if it does not exist.
    fn delete_version(
        &self,
        id: VersionId,
        now: Millis,
    ) -> impl Future<Output = StoreResult<()>> + Send;
}

/// Environments.
pub trait EnvironmentRepo: Send + Sync {
    /// Stores an environment. [`StoreError::NameTaken`] if the key is
    /// stored under another id.
    fn insert_environment(
        &self,
        environment: &Environment,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    fn environment(
        &self,
        id: EnvironmentId,
    ) -> impl Future<Output = StoreResult<Option<Environment>>> + Send;
    fn environment_by_key(
        &self,
        key: &str,
    ) -> impl Future<Output = StoreResult<Option<Environment>>> + Send;
    /// Environments in a state, oldest first.
    fn list_environments_in_state(
        &self,
        state: EnvironmentState,
    ) -> impl Future<Output = StoreResult<Vec<Environment>>> + Send;
    /// Environments that no version refers to and that were last used
    /// before `cutoff`, least recently used first.
    fn list_environments_unused_since(
        &self,
        cutoff: Millis,
    ) -> impl Future<Output = StoreResult<Vec<Environment>>> + Send;
    /// Stores a new state and size if `revision` is the stored one.
    /// Returns the row as stored.
    fn set_environment_state(
        &self,
        id: EnvironmentId,
        revision: i64,
        state: EnvironmentState,
        size: Option<i64>,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Environment>> + Send;
    /// Records that the environment was used at `now`. The time never
    /// moves back. The revision stays, so that a use does not make a change
    /// of state fail.
    fn touch_environment(
        &self,
        id: EnvironmentId,
        now: Millis,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Deletes the environment if `revision` is the stored one.
    /// [`StoreError::InUse`] while a version refers to it. Deleting an
    /// environment that does not exist succeeds.
    fn delete_environment(
        &self,
        id: EnvironmentId,
        revision: i64,
    ) -> impl Future<Output = StoreResult<()>> + Send;

    /// The environment's claim row; `None` for one never claimed.
    fn environment_claim(
        &self,
        id: EnvironmentId,
    ) -> impl Future<Output = StoreResult<Option<EnvironmentClaim>>> + Send;

    /// Claims the build of the environment for `member` (C97): in one
    /// transaction, under the environment row's lock, when no member
    /// holds the claim the caller gets the next number of the row, and
    /// the claim is the caller's. Otherwise the holder is answered. The
    /// state of the row is not changed: the deployer sets `building`.
    /// [`StoreError::NotFound`] when the environment does not exist.
    fn claim_environment(
        &self,
        id: EnvironmentId,
        member: &NodeId,
        now: Millis,
    ) -> impl Future<Output = StoreResult<EnvironmentClaimed>> + Send;

    /// Ends the claim `end.number` of `end.member` with a finished tree named
    /// `end.tree`, in one transaction: the row records the name and is
    /// `ready` with `size`, the claim is let go. The tree the row records
    /// before this call is the one the new one replaces, read inside the
    /// transaction (C145); `replaced` names it only for a row that
    /// records none (the key of earlier releases). The replaced tree
    /// becomes an old tree, and the `wanted` number of every space that
    /// uses the environment is raised, so that instances from the old
    /// tree are replaced (C97). An old tree of the new tree's own name,
    /// left by an earlier row of the same key, is forgotten. [`StoreError::Conflict`] when the claim is not the
    /// caller's any more (the member was cleaned, or declared gone and
    /// its claim given to another): nothing is written then.
    fn finish_environment_claim(
        &self,
        id: EnvironmentId,
        end: &ClaimEnd<'_>,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Environment>> + Send;

    /// Lets go of the claim `number` of `member` without a tree: the
    /// environment gets `state` (a `failed` one, or `ready` again when it
    /// has a tree). `caller` is the member that asks. The claim is let go
    /// only when `member` is the caller, or when the row of `member` is
    /// ended or gone: a claim of a member that lives is never let go by
    /// another (C147(3)). Whether the claim was let go.
    fn release_environment_claim(
        &self,
        id: EnvironmentId,
        number: i64,
        member: &NodeId,
        caller: &NodeId,
        state: EnvironmentState,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// The claims `member` holds: the environment and the claim's number.
    /// A Hub reads its own at its start: what a process that ended
    /// before it (its own predecessor, or the one it succeeds) was
    /// building is not being built.
    fn claims_of(
        &self,
        member: &NodeId,
    ) -> impl Future<Output = StoreResult<Vec<(EnvironmentId, i64)>>> + Send;

    /// Every build that is claimed now: the environment, the member that
    /// holds the claim and its number.
    fn held_builds(
        &self,
    ) -> impl Future<Output = StoreResult<Vec<(EnvironmentId, NodeId, i64)>>> + Send;

    /// The names of every tree that a row records or a claim is making:
    /// per environment its recorded name (else its key), `<key>.<number>`
    /// of a held claim, and the old trees. What lies under the
    /// environments' directory and is none of these is unrecorded.
    fn recorded_trees(&self) -> impl Future<Output = StoreResult<Vec<String>>> + Send;

    /// The old trees that became old before `cutoff` and that nothing
    /// holds any more (C73): no version that uses the environment has an
    /// entry of a member that is not ended or an unfinished run, and no
    /// claim of such a member is on it. Oldest first.
    fn removable_old_trees(
        &self,
        cutoff: Millis,
    ) -> impl Future<Output = StoreResult<Vec<OldTree>>> + Send;

    /// Forgets an old tree, once it is removed. Nothing if it is not one.
    fn forget_old_tree(&self, name: &str) -> impl Future<Output = StoreResult<()>> + Send;

    /// Claims a writable cache for `member`. The claim of a member that
    /// is gone stays until the janitor releases it after the wait: nothing
    /// else releases it (C112(3)). `Ok` when the claim was made; `Err`
    /// with the claim that stands, also when it is the caller's own.
    fn claim_cache(
        &self,
        cache: &str,
        member: &NodeId,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Result<CacheClaim, CacheClaim>>> + Send;

    /// Lets go of a cache's claim of `member`. Whether it was the
    /// caller's.
    fn release_cache(
        &self,
        cache: &str,
        member: &NodeId,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// A cache's claim.
    fn cache_claim(
        &self,
        cache: &str,
    ) -> impl Future<Output = StoreResult<Option<CacheClaim>>> + Send;
}

/// The longest wait the store counts with, in ms: a longer one is taken
/// as this one, so that a time plus a wait stays a number the database
/// holds (about 73 million years).
pub const LONGEST_WAIT_MS: Millis = i64::MAX / 4;

/// A wait in ms, no longer than [`LONGEST_WAIT_MS`].
pub fn wait_ms(wait: Duration) -> Millis {
    i64::try_from(wait.as_millis())
        .unwrap_or(LONGEST_WAIT_MS)
        .min(LONGEST_WAIT_MS)
}

/// Refuses a member's id, a member's name or a lease's name that the two
/// databases would not treat alike (C113(4)): an empty one, one that
/// holds U+0000, and one longer than
/// [`openseat_types::text::MAX_INDEXED_BYTES`], which PostgreSQL's
/// indexes refuse and SQLite stores.
pub fn check_name(name: &str) -> StoreResult<()> {
    if name.is_empty() {
        return Err(StoreError::Invalid("a name is empty"));
    }
    if name.contains('\0') {
        return Err(StoreError::Invalid("a name holds the character U+0000"));
    }
    if name.len() > openseat_types::text::MAX_INDEXED_BYTES {
        return Err(StoreError::Invalid(
            "a name is longer than 1024 bytes, the most the store takes in a name",
        ));
    }
    Ok(())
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

    /// Takes or renews the lease `name` for the member `node`, for `ttl`
    /// from now by the database's clock (on SQLite the host's). A member
    /// that drains takes no lease (piece 5.2e1): [`Leased::NotAMember`]. A renewal
    /// by the holder keeps the fencing number; a new holder gets the next.
    /// [`Leased::Other`] while another member holds it;
    /// [`Leased::NotAMember`] for an ended member. A lease whose holder is
    /// ended is free at once. The `hub` lease and the mark of a database
    /// that was left are not a member's: [`StoreError::Invalid`].
    /// So is a name that [`check_name`] refuses. A `ttl` longer than
    /// [`LONGEST_WAIT_MS`] is taken as that. On Postgres no row of `nodes`
    /// is locked (C113(2)): the member's lock, shared, keeps the member
    /// from being ended before the lease is its own.
    fn hold_lease(
        &self,
        name: &str,
        node: &NodeId,
        ttl: Duration,
    ) -> impl Future<Output = StoreResult<Leased>> + Send;

    /// Gives up the lease as `held` names it. A lease that has passed to
    /// another holder is left alone.
    fn drop_lease(&self, held: &LeaseHeld) -> impl Future<Output = StoreResult<()>> + Send;

    /// Renews the lease `name` for the member `node`, for `ttl` from now,
    /// and only that: a lease that is free, has run out or is another
    /// member's is not taken, and the answer is `None` (stage 5, piece
    /// 5.2e1). The number is kept. A member that is `active` or `joining`
    /// may renew what it holds; one that drains, or is ended, may not. The
    /// state is read under the member's lock, shared.
    fn renew_lease(
        &self,
        name: &str,
        node: &NodeId,
        ttl: Duration,
    ) -> impl Future<Output = StoreResult<Option<LeaseHeld>>> + Send;

    /// Gives up the lease `name` when `node` holds it, whatever its
    /// fencing number. Whether it was held.
    fn drop_lease_of(
        &self,
        name: &str,
        node: &NodeId,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
}

/// The members of a cluster (stage 5, milestone 5.2): one row for each
/// start of a node, its heartbeat, and the acts that end a member.
///
/// These methods take no time from the caller: a member's times are the
/// database's own on Postgres, and the host's on SQLite, where there is
/// one node and so one clock.
///
/// A member is ended (`gone` or `left`) by one of five acts, each of
/// which deletes its heartbeat row and copies the heartbeat's time into
/// `last_beat_at`: [`MemberRepo::declare_gone`], the succession and the
/// stale rows of [`MemberRepo::join_member`], [`MemberRepo::leave_member`]
/// and a command's take of the `hub` lease.
pub trait MemberRepo: Send + Sync {
    /// Every row of the name, ended ones too, oldest first, each with its
    /// heartbeat if it has one.
    fn members_named(
        &self,
        name: &str,
    ) -> impl Future<Output = StoreResult<Vec<(Member, Option<Beat>)>>> + Send;

    /// Makes `member` a member, `joining`, in one transaction, in this
    /// order:
    ///
    /// 0. a row with `member.id` exists: a join sent again after its
    ///    answer was lost. A row that is not ended is answered as the
    ///    member, and nothing is written; an ended one gives
    ///    [`JoinRefused::Changed`]. So a caller whose join failed without
    ///    an answer joins again with the same id, not with a new one,
    ///    which the row it may have left would refuse as
    ///    [`JoinRefused::NameHeld`];
    /// 1. a command holds the `hub` lease: [`JoinRefused::CommandHolds`].
    ///    A `hub` lease that has run out does not refuse, and the join
    ///    raises its fencing number, so that the command that held it
    ///    cannot renew it beside the member (C113(1));
    /// 2. `rule.succeeds` names a row that cannot be succeeded:
    ///    [`JoinRefused::Changed`]. A row can be succeeded when it is not
    ///    ended, or left as `stopped_running` and is not cleaned;
    /// 3. `rule.succeeds` names a row that can be: it becomes `gone` as
    ///    `succeeded`, with `last_beat_at` and `cleaned_at`; its running
    ///    runs move to the new id; its unfinished deployments are ended;
    /// 4. another row of the name is not ended: with a heartbeat older
    ///    than `rule.node_timeout` it becomes `gone` as `silent`,
    ///    otherwise [`JoinRefused::NameHeld`];
    /// 5. with `rule.alone`, the same for the members of other names:
    ///    [`JoinRefused::NotAlone`] for one with a fresh heartbeat;
    /// 6. a member that is not ended is of a release more than one away:
    ///    [`JoinRefused::Behind`] or [`JoinRefused::Ahead`];
    /// 7. the row is inserted, on Postgres with its heartbeat row.
    ///
    /// An id or a name that [`check_name`] refuses is
    /// [`StoreError::Invalid`].
    ///
    /// A refusal writes nothing. On SQLite every other row that is not
    /// ended is stale, whatever its name and its heartbeat: the lock on
    /// the database file is the proof that its process has ended. It is
    /// ended as `silent` and cleaned in the same transaction, and ended
    /// rows older than a day are removed. On Postgres a row ended as
    /// `silent` here is cleaned by the janitor's next pass.
    fn join_member(
        &self,
        member: &NewMember,
        rule: &JoinRule,
    ) -> impl Future<Output = StoreResult<Joined>> + Send;

    /// [`MemberRepo::join_member`], and the deployments the join ended
    /// with the members it ended (C120(3)): the unfinished ones of the
    /// row it succeeded and, on SQLite, of every row it cleaned, each
    /// with the state it was in. The join ends them in the database
    /// alone; the process that joined writes the rest of each end, as
    /// the member that drove it would have. None when the join was
    /// refused, or answered a row that an earlier call made.
    fn join_member_ending(
        &self,
        member: &NewMember,
        rule: &JoinRule,
    ) -> impl Future<Output = StoreResult<(Joined, Vec<EndedDeployment>)>> + Send;

    /// Records what the member `id` says of its likeness (§6), which its
    /// join could not write: the keys are read after the join, so that a
    /// start whose keys cannot be read is refused after it joined
    /// (C121(1)). Whether it was recorded: only while the row is not
    /// ended. A row that is ended, or that is not there, is left as it
    /// is.
    fn record_member_fingerprints(
        &self,
        id: &NodeId,
        fingerprints: &BTreeMap<String, String>,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// When an administrator confirmed that the installation's spaces
    /// may run on several nodes (C98), if one did.
    fn confirmation(&self) -> impl Future<Output = StoreResult<Option<Millis>>> + Send;

    /// Records the confirmation of C98, by the user `by`. A confirmation
    /// that is recorded is not replaced: asked again, the call changes
    /// nothing. Whether this call recorded it.
    fn confirm_several_nodes(&self, by: UserId) -> impl Future<Output = StoreResult<bool>> + Send;

    /// Makes a `joining` member `active`: when another member has seen
    /// its file, or no other member is active. When another member is
    /// active and the confirmation of C98 is not recorded, the answer is
    /// [`MemberActivated::Unconfirmed`] and the member stays `joining`.
    ///
    /// When the newest earlier row of the member's name is `gone` and was
    /// drained, the member becomes `draining` in the same transaction,
    /// with the deadline of that row ([`MemberActivated::Draining`]): a
    /// rejoin does not undo a drain, and the row is never `active` in
    /// between (stage 5, piece 5.2e1).
    fn activate_member(
        &self,
        id: &NodeId,
    ) -> impl Future<Output = StoreResult<MemberActivated>> + Send;

    /// The members that are `joining` and that no member has seen yet.
    fn unseen_members(&self) -> impl Future<Output = StoreResult<Vec<Member>>> + Send;

    /// Records that the member `by` read the file of `joining` and found
    /// it equal. Whether it was recorded: only while `joining` is
    /// `joining` and not yet seen, and `by` is `active`.
    fn witness_member(
        &self,
        joining: &NodeId,
        by: &NodeId,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// A heartbeat: one statement on the heartbeat's row, on the condition
    /// that the member is not ended. `published` replaces what the member
    /// published; `None` leaves it. A Hub on Postgres sends its
    /// heartbeats through its hold, not through this method.
    fn beat(
        &self,
        id: &NodeId,
        published: Option<&str>,
    ) -> impl Future<Output = StoreResult<Beaten>> + Send;

    /// Moves an `active` member to `draining`, with its deadline, and
    /// records when (`drained_at`). Whether it did: false in every other
    /// state, `draining` included, and false when no other member is
    /// `active`: the last member that works is not drained. That is read
    /// in the transaction, under the schema's guard, so that of two drains
    /// of the last two active members one is refused (stage 5, piece
    /// 5.2e1). A SQLite database has one member and makes no such check. There
    /// is no way back (C109).
    fn drain_member(
        &self,
        id: &NodeId,
        deadline: Option<Millis>,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// The first step of ending a silent member (C94): `gone` as
    /// `silent`, on the condition that its heartbeat is still the one the
    /// caller saw and that `lease` is held. Nothing but the member's two
    /// rows is written. Whether it was declared.
    fn declare_gone(
        &self,
        id: &NodeId,
        seen_beat_at: Millis,
        lease: &LeaseHeld,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// The ended members that still have to be cleaned: `gone`, or left
    /// as `stopped_running` with a last heartbeat older than
    /// `node_timeout`.
    fn uncleaned_members(
        &self,
        node_timeout: Duration,
    ) -> impl Future<Output = StoreResult<Vec<NodeId>>> + Send;

    /// The second step (C94), under `lease`: ends the member's unfinished
    /// deployments, sets `cleaned_at` and records the event `node.gone`,
    /// in one transaction. `None` when the member is cleaned already, is
    /// not ended, or does not exist. [`StoreError::Unavailable`] when the
    /// lease is not held: nothing was committed.
    fn clean_member(
        &self,
        id: &NodeId,
        lease: &LeaseHeld,
    ) -> impl Future<Output = StoreResult<Option<GoneReport>>> + Send;

    /// Ends the member at an orderly stop (C111). Without `running`:
    /// `left` as `stopped`, cleaned; false, and nothing changed, while an
    /// unfinished run or deployment names the member. With `running`:
    /// `left` as `stopped_running`, not cleaned. False for a member that
    /// is ended already. With either, a drain of the node is over: no row
    /// of its name keeps it.
    fn leave_member(
        &self,
        id: &NodeId,
        running: bool,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// Every member, oldest first, each with its heartbeat if it has one.
    fn members(&self) -> impl Future<Output = StoreResult<Vec<(Member, Option<Beat>)>>> + Send;

    fn member(&self, id: &NodeId) -> impl Future<Output = StoreResult<Option<Member>>> + Send;

    /// Removes the ended and cleaned members that ended before `before`
    /// and that no unfinished run or deployment names, under `lease`. How
    /// many were removed.
    fn delete_ended_members(
        &self,
        before: Millis,
        lease: &LeaseHeld,
    ) -> impl Future<Output = StoreResult<u64>> + Send;

    /// The database's time now; on SQLite the host's.
    fn database_now(&self) -> impl Future<Output = StoreResult<Millis>> + Send;
}

/// Where the instances of a space run among the members of a cluster
/// (stage 5, piece 5.2c1; C84, C99, C126).
///
/// Every write is one transaction that first locks the space's row of
/// `space_placement`, made if absent, and reads the entries under the
/// lock; it raises the row's `revision` when it changed something. So the
/// decisions about one space happen one at a time, on every node. No
/// method tries again by itself.
///
/// **Counted** are the entries of members that are `joining`, `active`
/// or `draining`, and of a member that left as `stopped_running` until
/// it is cleaned (C111). An entry is **current** when its `wanted` is
/// the row's number. The rules:
///
/// * current entries never exceed the maximum, and all counted entries
///   together never exceed twice the maximum;
/// * the minimum is asked of the current entries of members that are not
///   `draining`.
///
/// On a database of one Hub nothing calls these methods: its dispatcher
/// decides alone.
pub trait PlacementRepo: Send + Sync {
    /// Asks for a place: one is added to the node's entry when the rules
    /// allow.
    ///
    /// * The space does not exist, or the node is not a member that is
    ///   `joining`, `active` or `draining`: [`Claimed::Full`].
    /// * `wanted` is not the row's number: [`Claimed::Stale`] with the
    ///   row's.
    /// * `user` names a user whose own instance a counted member other
    ///   than the node has: [`Claimed::UserElsewhere`].
    /// * [`ClaimReason::Demand`]: `Full` when the current entries have
    ///   reached the maximum, or all entries twice the maximum.
    /// * [`ClaimReason::Minimum`]: as `Demand`, and `Full` also when the
    ///   minimum is met, or the node is `draining`, or, while
    ///   `short_for_ms` is under 30 seconds, the node holds more of the
    ///   space's current instances than an active member that is not
    ///   draining and can start the version: it publishes `can_start` and
    ///   does not name the version `unavailable` (C166).
    /// * [`ClaimReason::Candidate`]: `Full` only when all entries have
    ///   reached twice the maximum.
    ///
    /// A claim whose number is the row's also writes the row's minimum
    /// from its limits, whatever its answer (C126).
    fn claim_place(&self, claim: &PlaceClaim) -> impl Future<Output = StoreResult<Claimed>> + Send;

    /// Subtracts one from the node's entry, and one from the count of
    /// `user`'s own instance when the node has it, removing the row of
    /// the user at zero (C131(6)): the binding is counted per claim, and
    /// the instance that ends gives back what its claim added. An entry
    /// that is not there changes nothing.
    fn release_place(
        &self,
        node: &NodeId,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        user: Option<UserId>,
    ) -> impl Future<Output = StoreResult<()>> + Send;

    /// Subtracts one from the node's entry before the node stops an idle
    /// instance. `false`, and nothing subtracted, when the space would
    /// have fewer than its minimum left: `min` for an entry that is
    /// current, the row's minimum for one of an earlier number, and none
    /// when `min` is 0. What is left are the current entries of the members
    /// that are not `draining`; for a node that is not `draining` and an
    /// entry of an earlier number, their entries of every number. The
    /// holder of a space kept on one member gives its places up at once
    /// when it is `draining`. A call whose number is the row's writes the
    /// row's minimum. `true` when the node has no such entry, but for a
    /// `draining` node that has one of `version` at another number: that
    /// one was stamped anew and the node does not know. With `user`, the
    /// count of that user's own instance goes down by one with the entry,
    /// as a release does (C131(6)).
    fn shrink_place(
        &self,
        node: &NodeId,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        min: u32,
        user: Option<UserId>,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// Moves the node's entry of `version` from the number `from` to
    /// `to` (C99). Nothing is moved, and [`Restamped::Stale`] answered,
    /// when `to` is not the row's number. A place stamped anew checks the
    /// maximum `max` as a claim does (C131(5)): no more than fit under
    /// it, counting the entries of every member that are at `to`, are
    /// moved; the others stay at `from` and the answer names how many.
    /// The entry of a `draining` node is moved whole, and one of another
    /// node at least up to the row's minimum without the draining nodes'.
    fn restamp_place(
        &self,
        node: &NodeId,
        space: SpaceId,
        version: VersionId,
        from: i64,
        to: i64,
        max: u32,
    ) -> impl Future<Output = StoreResult<Restamped>> + Send;

    /// Makes the space's row if it has none and, when `wanted` is the
    /// row's number, writes `min` as its minimum (C126). The row's
    /// number. `0`, and nothing written, for a space that does not exist.
    fn declare_place(
        &self,
        space: SpaceId,
        wanted: i64,
        min: u32,
    ) -> impl Future<Output = StoreResult<i64>> + Send;

    /// Makes the space's row if it has none, with the number 0 and the
    /// minimum 0, and leaves a row that is there as it is, whatever its
    /// minimum (C143, L3). The row's number. `0`, and nothing made, for a
    /// space that does not exist. A caller that writes no minimum of a
    /// row another node may have made in the meantime calls this, and
    /// not [`PlacementRepo::declare_place`].
    fn make_place(&self, space: SpaceId) -> impl Future<Output = StoreResult<i64>> + Send;

    /// Adds one to the space's `wanted` number and writes `min` as its
    /// minimum: the space's spec changed. The new number.
    /// [`StoreError::NotFound`] for a space that does not exist, or that
    /// has no row. From piece 5.2c2 on the writes that change a spec
    /// raise the number in their own transaction themselves, and write
    /// the minimum the space's own settings set; tests call this.
    fn raise_wanted(
        &self,
        space: SpaceId,
        min: u32,
    ) -> impl Future<Output = StoreResult<i64>> + Send;

    /// Compares the node's entries with `running`, which is everything
    /// the node runs: an entry above what runs is lowered to it, and so
    /// is the count of a user's own instance that the node has (a row
    /// that is left at zero is removed, C131(6)). Nothing is added. What
    /// runs above its entry is answered. One transaction for each space.
    /// The spaces of `unseen` are left as they are: those named, and with a
    /// backend each space that is on it, has a version there, or is on no
    /// backend yet.
    fn set_own_entries(
        &self,
        node: &NodeId,
        running: &[RunningPlaces],
        unseen: &Unseen,
    ) -> impl Future<Output = StoreResult<Vec<Dropped>>> + Send;

    /// The entries of a space, counted or not, in the order of owner,
    /// version and number.
    fn entries_of(&self, space: SpaceId) -> impl Future<Output = StoreResult<Vec<Entry>>> + Send;

    /// Every entry, in the order of space, owner, version and number.
    fn entries_all(&self) -> impl Future<Output = StoreResult<Vec<Entry>>> + Send;

    /// The spaces whose current entries, of members that are `joining` or
    /// `active` or left as `stopped_running` and are not cleaned, are
    /// fewer than the row's minimum: one statement, whatever the number
    /// of spaces, and whether or not any member has an instance of them
    /// (F17). In the order of their ids.
    fn below_minimum(&self) -> impl Future<Output = StoreResult<Vec<BelowMinimum>>> + Send;

    /// The `wanted` number of each space asked for, in the order asked;
    /// `0` for a space without a row.
    fn wanted_of(
        &self,
        spaces: &[SpaceId],
    ) -> impl Future<Output = StoreResult<Vec<(SpaceId, i64)>>> + Send;

    /// The space's row, if it has one.
    fn placement_of(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Option<PlacementRow>>> + Send;

    /// Makes `node` the holder of the space (C75) when it has none, and
    /// answers the holder: `node` when it is, or the member that is. The
    /// one the instances there are name is the holder, when members
    /// have any (most instances, lowest id among equals); else `node`.
    /// `None` for a space that does not exist and for a node that is not
    /// a member that may hold places. A first claim and a first take of a
    /// run write the holder in their own transaction; this is the call
    /// for the rest.
    fn hold_space(
        &self,
        space: SpaceId,
        node: &NodeId,
    ) -> impl Future<Output = StoreResult<Option<NodeId>>> + Send;

    /// Clears the holder of the space when it is `node`. Whether it was.
    fn free_space(
        &self,
        space: SpaceId,
        node: &NodeId,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// Clears the holder of the space when it is `node`, and `node` has
    /// nothing of the space counted: no place of any version, so that an
    /// instance that crashed and is not yet confirmed stopped still
    /// keeps the holder (C75; stage 5, piece 5.2e1). The row's number
    /// rises and the event `space.holder_freed` is recorded in the same
    /// transaction. Whether the holder was cleared.
    fn free_drained_holder(
        &self,
        space: SpaceId,
        node: &NodeId,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// The member that holds the space alone, if one does.
    fn holder_of(&self, space: SpaceId)
    -> impl Future<Output = StoreResult<Option<NodeId>>> + Send;

    /// What the space's own settings say of `capacity.nodes`; `None` when
    /// they say nothing or the space is not there. The installation's and
    /// the content type's defaults are not known to the store (C75).
    fn own_nodes_of(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Option<openseat_types::settings::Nodes>>> + Send;

    /// The spaces whose holder is `node`, in the order of their ids (C75).
    fn spaces_held_by(
        &self,
        node: &NodeId,
    ) -> impl Future<Output = StoreResult<Vec<SpaceId>>> + Send;

    /// Clears the holder of the space when it is `node` and `node` is an
    /// ended member: the janitor's departure work, done once the wait of
    /// §4 is over for a member that was gone, or at once for one that
    /// left with nothing running (stage 5, piece 5.2d3; C157). The row's
    /// number rises and the event `space.holder_freed` is recorded in the
    /// same transaction. Whether the holder was cleared: `false` for a
    /// space that another member holds, that has no holder, or whose
    /// `node` is not ended. [`StoreError::Unavailable`] when the lease is
    /// not held: nothing was committed.
    fn free_ended_holder(
        &self,
        space: SpaceId,
        node: &NodeId,
        lease: &LeaseHeld,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// Makes the member `to` the holder of the spaces that `from` holds: a
    /// later process of the same node takes back what the janitor has not
    /// freed (C92, C100). In one transaction, and only while `from` is
    /// `gone` as `silent`, or `left` as `stopped_running` and cleaned
    /// (C111; before the cleaning it is succeeded), and its last heartbeat
    /// is less than `within` old by the database's clock; `within` is at
    /// most the wait of §4, after which the janitor frees them. A member
    /// that ended in another way gives nothing back. The spaces, in the
    /// order of their ids.
    ///
    /// The lock of the placement row decides between this and
    /// [`Self::free_ended_holder`], and the later one finds nothing. Each
    /// row's number rises.
    ///
    /// The caller has the proof that the earlier process of the node has
    /// ended (C93). A space that another member holds, or that nobody
    /// holds, is left as it is; so is one with an instance that runs
    /// elsewhere (a pod) and belongs to a member other than `to`: that
    /// member stops it, and the space waits for its freeing.
    fn take_back_spaces(
        &self,
        from: &NodeId,
        to: &NodeId,
        within: std::time::Duration,
    ) -> impl Future<Output = StoreResult<Vec<SpaceId>>> + Send;

    /// The member that has the user's own instance of the space, counted
    /// or not.
    fn bound_instance(
        &self,
        space: SpaceId,
        user: UserId,
    ) -> impl Future<Output = StoreResult<Option<NodeId>>> + Send;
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

    /// Stores `event` as the event that says the deployment ended,
    /// unless such an event is stored already (stage 5, C130(2)).
    /// Whether it was stored now.
    ///
    /// The key is the deployment and the event's kind, not the event's
    /// id: an event of the deployment's space that has the kind of
    /// `event` and whose detail names the deployment is that end,
    /// stored, whoever wrote it and under whatever id. Of two calls at
    /// once, on one node or two, one stores its event and the other
    /// answers `false`. The event is stored with the space of the
    /// deployment's row. A deployment that has no row gets no event:
    /// `false`.
    fn insert_end_event(
        &self,
        deployment: DeploymentId,
        event: &Event,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// Whether an event of the kind `kind` that says the deployment
    /// ended is stored: what [`EventRepo::insert_end_event`] asks
    /// before it stores one.
    fn end_event_stored(
        &self,
        deployment: DeploymentId,
        kind: &str,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
}

/// Runs of job-kind spaces and the outputs they publish.
pub trait RunRepo: Send + Sync {
    fn insert_run(&self, run: &Run) -> impl Future<Output = StoreResult<()>> + Send;
    fn run(&self, id: RunId) -> impl Future<Output = StoreResult<Option<Run>>> + Send;

    /// The runs of a space, newest first, those before `before` only.
    fn list_runs(
        &self,
        space: SpaceId,
        before: Option<RunId>,
        limit: u32,
    ) -> impl Future<Output = StoreResult<Vec<Run>>> + Send;

    /// Every run that is `queued` or `running`, oldest first.
    fn list_unfinished_runs(&self) -> impl Future<Output = StoreResult<Vec<Run>>> + Send;

    /// The runs of one space that are `queued` or `running`, oldest first:
    /// what a move waits on (C119).
    fn list_unfinished_runs_of(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Vec<Run>>> + Send;

    /// Writes the run if its stored revision is the given one and its
    /// stored state is `expected`. Returns the stored row.
    fn update_run(
        &self,
        run: &Run,
        expected: RunState,
    ) -> impl Future<Output = StoreResult<Run>> + Send;

    /// Deletes the finished runs of a space beyond the newest `keep`
    /// runs, except those that produced an output that is still stored, and
    /// the migration that succeeded of a stored version without a
    /// `definition_version`, which nothing else may show
    /// ([`DeploymentRepo::migration_succeeded`]).
    /// Returns the ids of the deleted runs, whose logs can go: none for a
    /// space whose owner is not known.
    fn prune_runs(
        &self,
        space: SpaceId,
        keep: u32,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Vec<RunId>>> + Send;

    /// Records the run a deployment started. The deployment's revision
    /// stays as it is: the task that carries the deployment out holds the
    /// row and goes on updating it.
    fn set_deployment_run(
        &self,
        deployment: DeploymentId,
        run: RunId,
    ) -> impl Future<Output = StoreResult<()>> + Send;

    /// Stores a requested run if `gate` admits it (stage 5, C84). One
    /// transaction: the space's placement row is locked first, then the
    /// space's unfinished runs are read and the gate decides over them,
    /// so two requests at two members cannot both find room for one.
    /// Nothing is stored unless the answer is [`Admitted::Yes`].
    fn request_run(
        &self,
        run: &Run,
        gate: RunGate,
    ) -> impl Future<Output = StoreResult<Admitted>> + Send;

    /// Takes the waiting run `run` for the member `node` (stage 5, C84):
    /// writes it `running` with what `run` holds for its start
    /// (`updated_at`, `started_at`, `instance_id`, `time_limit`), the
    /// taker's id and `deadline`, on the condition that the stored row is
    /// `queued` at `run`'s revision. One transaction under the space's
    /// placement row: the space is not held by another member, and
    /// `gate` allows one more over the space's running runs.
    ///
    /// A run with the trigger `migrate` is taken only while a deployment
    /// that names it (`run_id`) is `migrating`, and only while no other
    /// migration of the space runs, waits for longer, or may still run as a
    /// stray unit at `run.updated_at` (EL5). Otherwise: `Taken::NoRoom`.
    ///
    /// A take that finds the row `running` under `node` with the
    /// instance that `run` holds is the same take, made before and
    /// answered again (C41, C129(3)): `Taken::Yes` with the stored row.
    fn take_run(
        &self,
        run: &Run,
        node: &NodeId,
        gate: TakeGate,
        deadline: bool,
    ) -> impl Future<Output = StoreResult<Taken>> + Send;

    /// As `update_run`, written as the run's holder (C83, C129(4)): on
    /// the condition that the row names `node` too. `Conflict` when the
    /// row names another member, as when it changed.
    fn update_run_as(
        &self,
        run: &Run,
        expected: RunState,
        node: &NodeId,
    ) -> impl Future<Output = StoreResult<Run>> + Send;

    /// Records that the run, `running` under `node`, has a deadline: a
    /// timer was armed for it and the helper answered (C141(1)). A run is
    /// taken with no deadline, and the one who armed the first writes
    /// this: the janitor reads the flag as proof that the run was
    /// stopped, so it is never written before the arming. It changes
    /// nothing else of the row, its revision included: the task that
    /// carries the run goes on writing it. `has` is `false` for a run
    /// whose backend can no longer arm a deadline, so that the row does
    /// not claim a timer that the next one cannot keep (C151). Returns
    /// whether the row was written: `false` when it is not `running`
    /// under `node`.
    fn set_run_deadline(
        &self,
        run: RunId,
        node: &NodeId,
        has: bool,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// Moves a run from the member `from` to the member `to`, on the
    /// condition that its row names `from` and is `running` (C83), and
    /// that `from` is not a member that lives: a member that is not
    /// ended (`joining`, `active` or `draining`) keeps its runs, whoever
    /// asks (C90, C129(2)). The open row of the run's pod that names
    /// `from` passes to `to` in the same transaction, under `to`'s node
    /// name (piece 6.3-A). Returns whether it was moved; nothing is
    /// written otherwise.
    fn move_run(
        &self,
        run: RunId,
        from: &NodeId,
        to: &NodeId,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    fn insert_output(&self, output: &Output) -> impl Future<Output = StoreResult<()>> + Send;

    /// As `insert_output`, written as the holder of the output's run
    /// (stage 5, C124(4)): the record is stored only while the run's row
    /// names `node` and is `running`. Returns whether it is stored; a
    /// record by a member that no longer holds the run is refused.
    fn insert_output_as(
        &self,
        output: &Output,
        node: &NodeId,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    fn output(&self, id: OutputId) -> impl Future<Output = StoreResult<Option<Output>>> + Send;

    /// The outputs of a space, newest first.
    fn list_outputs(&self, space: SpaceId)
    -> impl Future<Output = StoreResult<Vec<Output>>> + Send;

    /// The output the space serves for `variant`; `""` is the default
    /// rendering (stage 3d).
    ///
    /// For a variant, this is the stored pointer, whatever the settings
    /// say: a variant that left the settings keeps it for seven days, so
    /// that it can come back (C30). A caller that serves or shows output
    /// asks only for the variants of the space's present settings, as
    /// the output index does.
    fn current_output(
        &self,
        space: SpaceId,
        variant: &str,
    ) -> impl Future<Output = StoreResult<Option<Output>>> + Send;

    /// Makes a stored output the space's current one, in one update, if
    /// the output's version is the space's active version and the current
    /// output, if there is one, is of an earlier run, and the output's run
    /// is not marked cancelled. Returns whether it was made current. An
    /// old run that finishes late never replaces newer output.
    ///
    /// An output of a variant becomes that variant's current output, by
    /// the same rule and one more: the variant is in the space's settings
    /// with the complete values the run used (C8, C30).
    fn publish_output(
        &self,
        output: OutputId,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// As `publish_output`, written as the holder of the output's run
    /// (stage 5, C83): the output is made current only while its run's
    /// row names `node` and is `running`. A run that was lost or moved
    /// publishes nothing through the member that held it before.
    fn publish_output_as(
        &self,
        output: OutputId,
        node: &NodeId,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// Writes a job-kind space as `update_space` does, the active
    /// version included, and in the same update sets what the space
    /// serves: `output`, or nothing. A variant whose complete values the
    /// update changes loses its current output in the same update (C30). For a deployment and a rollback,
    /// which make a version active and its output current at once.
    /// [`StoreError::NotFound`] when the version made active, or `output`,
    /// is not stored for the space; nothing is stored then.
    fn activate_job_version(
        &self,
        space: &Space,
        output: Option<OutputId>,
    ) -> impl Future<Output = StoreResult<Space>> + Send;

    /// As `activate_job_version`, and in the same update (stage 3d):
    ///
    /// * stores each run of `refresh`, unless a queued run of the same
    ///   variant, version and values is stored already (C18);
    /// * cancels the queued refresh runs of the space of other versions
    ///   (C31);
    /// * records each variant that leaves the settings with its complete
    ///   values (`variants_gone`), keeping its output and mail settings;
    /// * gives a variant that comes back its kept output and mail settings
    ///   if its complete values are those recorded, and deletes them
    ///   otherwise (C30).
    fn activate_job_version_with(
        &self,
        space: &Space,
        output: Option<OutputId>,
        refresh: &[Run],
    ) -> impl Future<Output = StoreResult<Activated>> + Send;

    /// Deletes an output that is not current. `InUse` if it is, or if its
    /// space's owner is not known: the caller keeps the files then.
    fn delete_output(&self, id: OutputId) -> impl Future<Output = StoreResult<()>> + Send;

    /// Records a unit that may still be running though its run is over,
    /// or replaces the record of the same run. Records whose time has
    /// passed by `now` are deleted at the same time.
    fn put_stray_unit(
        &self,
        unit: &StrayUnit,
        now: Millis,
    ) -> impl Future<Output = StoreResult<()>> + Send;

    /// The stray units of a space whose time has not passed by `now`.
    fn stray_units(
        &self,
        space: SpaceId,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Vec<StrayUnit>>> + Send;

    /// Forgets the stray unit of a run, once it is known to be gone.
    fn delete_stray_unit(&self, run: RunId) -> impl Future<Output = StoreResult<()>> + Send;
}

/// Integrations, connections and sources (stage 2b).
pub trait IntegrationRepo: Send + Sync {
    /// [`StoreError::NameTaken`] if another integration has the name.
    fn insert_integration(
        &self,
        integration: &Integration,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    fn integration(
        &self,
        id: IntegrationId,
    ) -> impl Future<Output = StoreResult<Option<Integration>>> + Send;
    fn integration_by_name(
        &self,
        name: &str,
    ) -> impl Future<Output = StoreResult<Option<Integration>>> + Send;
    /// Every integration, by name.
    fn list_integrations(&self) -> impl Future<Output = StoreResult<Vec<Integration>>> + Send;
    /// Writes the display name, the client secret and the scopes if the
    /// stored revision is the given one. With `scopes_changed`, every
    /// connection of the integration becomes `reconnect_needed`, and its
    /// generation goes up, in the same update (B2): a refresh that read the
    /// connection before then writes nothing. Returns the stored row.
    fn update_integration(
        &self,
        integration: &Integration,
        scopes_changed: bool,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Integration>> + Send;
    /// Deletes the integration with its connections and sources. Returns the
    /// connections that were deleted, whose tokens the caller asks the
    /// service to revoke. Deleting one that does not exist returns none.
    fn delete_integration(
        &self,
        id: IntegrationId,
    ) -> impl Future<Output = StoreResult<Vec<Connection>>> + Send;

    fn count_connections(
        &self,
        integration: IntegrationId,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
    fn connection(
        &self,
        user: UserId,
        integration: IntegrationId,
    ) -> impl Future<Output = StoreResult<Option<Connection>>> + Send;
    fn connection_by_id(
        &self,
        id: ConnectionId,
    ) -> impl Future<Output = StoreResult<Option<Connection>>> + Send;
    fn list_connections_of_user(
        &self,
        user: UserId,
    ) -> impl Future<Output = StoreResult<Vec<Connection>>> + Send;
    /// Every connection, for re-sealing under a new key.
    fn list_connections(&self) -> impl Future<Output = StoreResult<Vec<Connection>>> + Send;
    /// Stores the user's connection to the integration: a new row, or the
    /// replacement of the row with the same id, whose generation then goes
    /// up by one. [`StoreError::Conflict`] if the user has a connection to
    /// the integration under another id. Returns the stored row.
    fn put_connection(
        &self,
        connection: &Connection,
    ) -> impl Future<Output = StoreResult<Connection>> + Send;
    /// Replaces the tokens of a connection whose generation is still
    /// `generation` and whose state is `ok`, and raises the generation.
    /// Returns false, and writes nothing, if the connection was replaced,
    /// removed or marked for reconnecting meanwhile.
    fn replace_connection_tokens(
        &self,
        id: ConnectionId,
        generation: i64,
        tokens: &SealedTokens,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// Sets the state of a connection whose generation is still
    /// `generation`. Returns whether it did.
    fn set_connection_state(
        &self,
        id: ConnectionId,
        generation: i64,
        state: ConnectionState,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// Deletes the user's connection to the integration and returns it.
    fn delete_connection(
        &self,
        user: UserId,
        integration: IntegrationId,
    ) -> impl Future<Output = StoreResult<Option<Connection>>> + Send;

    fn source(&self, space: SpaceId) -> impl Future<Output = StoreResult<Option<Source>>> + Send;
    /// Sets the source of a space, replacing the one it had, with what
    /// was tried and why following stopped cleared. With `follow`, only
    /// while the space has no integration attached as `owner`, checked in
    /// the same transaction: otherwise [`StoreError::Conflict`] and
    /// nothing is stored. Returns the stored row.
    fn put_source(&self, source: &Source) -> impl Future<Output = StoreResult<Source>> + Send;

    /// The sources that are followed (stage 3a), by space.
    fn followed_sources(&self) -> impl Future<Output = StoreResult<Vec<Source>>> + Send;
    /// Records a try of `commit` by following: `tried_commit` becomes it,
    /// with `tries` one higher if it was it already and 1 otherwise; only
    /// while the source is still followed and at `revision`. Returns the
    /// stored row, or `None` when nothing was written.
    fn try_followed_commit(
        &self,
        space: SpaceId,
        revision: i64,
        commit: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Option<Source>>> + Send;
    /// Takes back a try by following that made no deployment because a
    /// deployment of the space had started or following had changed.
    /// Only while the source still has `tried`'s commit, not given up,
    /// with at least `tried`'s tries: with exactly those, the source gets
    /// `before`'s tried commit, tries and give-up again; with more (a
    /// person deployed the commit meanwhile), one try fewer. Returns
    /// whether it changed anything.
    fn undo_followed_try(
        &self,
        space: SpaceId,
        tried: &crate::model::Source,
        before: &crate::model::Source,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// Records a try of `commit` by a person's deployment from the source,
    /// whether or not the source is followed.
    fn note_tried_commit(
        &self,
        space: SpaceId,
        commit: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Marks `commit`, if it is still the one tried, as one following does
    /// not try again. Returns whether it changed anything.
    fn give_up_tried_commit(
        &self,
        space: SpaceId,
        commit: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// Turns following off with `reason`, if it is on, and, with
    /// `revision`, only while the source is at it. Returns the stored row
    /// when it was turned off now.
    fn stop_following(
        &self,
        space: SpaceId,
        revision: Option<i64>,
        reason: openseat_types::api::sources::FollowStop,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Option<Source>>> + Send;
    /// Records a sign-in in person of the user at `at`, unless a later one
    /// is recorded.
    fn record_sign_in(
        &self,
        user: UserId,
        at: Millis,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// The user's last sign-in in person, if one was recorded.
    fn last_sign_in(
        &self,
        user: UserId,
    ) -> impl Future<Output = StoreResult<Option<Millis>>> + Send;
    /// Removes the source of a space. Returns whether it had one.
    fn delete_source(&self, space: SpaceId) -> impl Future<Output = StoreResult<bool>> + Send;
    /// Records what a deployment from a source fetched. The deployment's
    /// revision stays as it is.
    fn set_deployment_source(
        &self,
        deployment: DeploymentId,
        source: &DeploymentSource,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    fn deployment_source(
        &self,
        deployment: DeploymentId,
    ) -> impl Future<Output = StoreResult<Option<DeploymentSource>>> + Send;
    /// What started the deployment that made the version (stage 3a).
    /// `request` for a version no deployment row names any more.
    fn version_trigger(
        &self,
        version: VersionId,
    ) -> impl Future<Output = StoreResult<openseat_types::api::deployments::DeploymentTrigger>> + Send;
    /// The source of the deployment that made the version.
    fn version_source(
        &self,
        version: VersionId,
    ) -> impl Future<Output = StoreResult<Option<DeploymentSource>>> + Send;

    /// The integrations attached to a space (stage 2b, milestone 2b.3).
    fn attachments(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Vec<Attachment>>> + Send;
    fn attachment(
        &self,
        space: SpaceId,
        integration: IntegrationId,
    ) -> impl Future<Output = StoreResult<Option<Attachment>>> + Send;
    /// Attaches an integration, replacing how it was attached before. A
    /// change of the way removes the grants given for it. As `owner`, only
    /// while the space does not follow its source, checked in the same
    /// transaction: otherwise [`StoreError::Conflict`] and nothing is
    /// stored. The same answer, whatever the way, when `owner` is not the
    /// space's now: the caller was allowed it under the owner it read.
    fn put_attachment(
        &self,
        attachment: &Attachment,
        owner: Owner,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Detaches an integration and removes the grants given for it (B10).
    /// Returns whether it was attached. [`StoreError::Conflict`], and
    /// nothing is removed, when `owner` is not the space's now.
    fn delete_attachment(
        &self,
        space: SpaceId,
        integration: IntegrationId,
        owner: Owner,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// After a space got a new owner: its grants lapse and its attachments
    /// as `owner` are removed (B10, §6).
    fn owner_changed(&self, space: SpaceId) -> impl Future<Output = StoreResult<()>> + Send;

    fn grant(
        &self,
        user: UserId,
        space: SpaceId,
        integration: IntegrationId,
    ) -> impl Future<Output = StoreResult<Option<Grant>>> + Send;
    fn grant_by_id(&self, id: GrantId) -> impl Future<Output = StoreResult<Option<Grant>>> + Send;
    fn grants_of_user(&self, user: UserId) -> impl Future<Output = StoreResult<Vec<Grant>>> + Send;
    /// Stores a grant, replacing the user's grant for the same space and
    /// integration, if what it was given for still holds, checked in the
    /// same transaction: the integration is attached to the space for
    /// viewers, the space's owner is the grant's, and the user has a
    /// connection in state `ok` with the grant's account and scopes. For a
    /// galaxy's space, `control_revision` is the one the viewer was shown
    /// and is the galaxy's now (galaxies, GX-62). Otherwise
    /// [`StoreError::Conflict`] and nothing is stored. A grant for a galaxy
    /// without a control revision, or for an account with one, is
    /// [`StoreError::Invalid`].
    fn put_grant(&self, grant: &Grant) -> impl Future<Output = StoreResult<()>> + Send;
    /// Removes a grant. Returns it, if it existed.
    fn delete_grant(&self, id: GrantId) -> impl Future<Output = StoreResult<Option<Grant>>> + Send;
    /// Records that a token was handed out for the grant.
    fn touch_grant(&self, id: GrantId, now: Millis)
    -> impl Future<Output = StoreResult<()>> + Send;

    /// The Hub-socket state of a space; the default if none was stored.
    fn space_hub(&self, space: SpaceId) -> impl Future<Output = StoreResult<SpaceHub>> + Send;
    fn set_self_access(
        &self,
        space: SpaceId,
        on: bool,
        now: Millis,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Stores the title and the settings of `space` and, if given, its
    /// self-access, in one transaction, only if the space's revision is
    /// still `space.revision`;
    /// raises the revision. `Conflict` if it changed, `NotFound` if the
    /// space is gone; nothing is stored then. Returns the space as stored.
    fn update_title_settings_and_self_access(
        &self,
        space: &Space,
        self_access: Option<bool>,
    ) -> impl Future<Output = StoreResult<Space>> + Send;
    fn set_approved(
        &self,
        space: SpaceId,
        approved: &Approved,
        now: Millis,
    ) -> impl Future<Output = StoreResult<()>> + Send;

    /// Every space secret, for re-sealing under a new key.
    fn list_all_secrets(&self) -> impl Future<Output = StoreResult<Vec<Secret>>> + Send;
    /// Replaces a sealed space secret if it is still sealed with
    /// `old_key_id`. Neither the secret's revision nor the space's changes:
    /// the value is the same. Returns whether it did.
    fn reseal_secret(
        &self,
        space: SpaceId,
        name: &str,
        old_key_id: &str,
        key_id: &str,
        ciphertext: &[u8],
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// Replaces an integration's sealed client secret if it is still sealed
    /// with `old_key_id`.
    fn reseal_integration_secret(
        &self,
        id: IntegrationId,
        old_key_id: &str,
        key_id: &str,
        ciphertext: &[u8],
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// Replaces a connection's sealed tokens, the same tokens under a new
    /// key, if its generation is still `generation`. The generation does
    /// not change.
    fn reseal_connection(
        &self,
        id: ConnectionId,
        generation: i64,
        tokens: &SealedTokens,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
}

/// The marks and pauses of schedules. A row is written and deleted with
/// the space's settings, by every write of them; these are the writes of
/// its own. A space has a row for the schedule of `[job]` (the variant
/// `""`) and one for each variant whose settings hold a schedule (stage
/// 3d); a variant that leaves the settings, or whose schedule is removed,
/// loses its row.
pub trait ScheduleRepo: Send + Sync {
    /// The row of the default rendering's schedule.
    fn schedule(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Option<ScheduleRow>>> + Send {
        self.variant_schedule(space, "")
    }

    /// The row of the schedule of `variant`; `""` is the default's.
    fn variant_schedule(
        &self,
        space: SpaceId,
        variant: &str,
    ) -> impl Future<Output = StoreResult<Option<ScheduleRow>>> + Send;

    /// The rows of one space, the default's first, then its variants' by
    /// name.
    fn space_schedules(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Vec<ScheduleRow>>> + Send;

    /// Every schedule, in the order of their spaces' ids and variants.
    fn list_schedules(&self) -> impl Future<Output = StoreResult<Vec<ScheduleRow>>> + Send;

    /// The schedules a look at `now` has to deal with, in the order of
    /// their spaces' ids and variants: those whose `next_at` is not
    /// worked out or is at or before `now`, and those whose mark is after
    /// `mark_above`.
    fn due_schedules(
        &self,
        now: Millis,
        mark_above: Millis,
    ) -> impl Future<Output = StoreResult<Vec<ScheduleRow>>> + Send;

    /// Stores `next_at` worked out from the row at `revision`. Returns
    /// whether the row was still at that revision; nothing is written
    /// otherwise. The revision does not change.
    fn set_schedule_next(
        &self,
        space: SpaceId,
        variant: &str,
        revision: i64,
        next_at: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// Forgets every stored `next_at`, so that each is worked out again.
    /// For the start of a process: a new release can read a schedule or a
    /// time zone differently from the one that stored the value.
    fn forget_schedule_nexts(&self) -> impl Future<Output = StoreResult<()>> + Send;

    /// Pauses or resumes the schedule. Resuming moves `mark` to `now`
    /// when it is earlier, in the same update, so that no firing of the
    /// paused time starts, whether or not a look came during the pause.
    /// Returns the row, or `None` when the space has no schedule.
    fn set_schedule_paused(
        &self,
        space: SpaceId,
        variant: &str,
        paused: bool,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Option<ScheduleRow>>> + Send;

    /// Deals with `firing`, in one update: moves `mark` of the schedule of
    /// `firing.variant` to it and `next_at` to the firing after it, on the
    /// condition that `mark` is still earlier and the schedule's key is
    /// the firing's, and with
    /// `run` inserts the run and records it as the last firing that
    /// started one. Returns whether the mark moved. `false` means the
    /// firing was dealt with already, by this holder or another, or the
    /// schedule changed or is gone; nothing is written then.
    fn fire_schedule(
        &self,
        space: SpaceId,
        firing: &Firing,
        run: Option<&Run>,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// As `fire_schedule` with a run, which is stored only if `gate`
    /// admits it (stage 5, C124(3)): a scheduled firing passes the gate
    /// of a requested run, in the firing's own transaction, the space's
    /// placement row locked first. `None` when the firing was dealt with
    /// already. Nothing is written, and the mark does not move, unless
    /// the answer is [`Admitted::Yes`].
    fn fire_run(
        &self,
        space: SpaceId,
        firing: &Firing,
        run: &Run,
        gate: RunGate,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Option<Admitted>>> + Send;

    /// Sets `mark` to `now` if it is still `expected`: for a mark written
    /// while the clock was wrong. Returns whether it was set.
    fn reset_schedule_mark(
        &self,
        space: SpaceId,
        variant: &str,
        expected: Millis,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
}

/// Mail (stage 3a): a space's settings, the outbox and the hourly counts.
pub trait MailRepo: Send + Sync {
    /// The settings of the space's default rendering.
    fn mail_settings(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Option<SpaceMail>>> + Send {
        self.variant_mail_settings(space, "")
    }

    /// The settings of `variant` itself (stage 3d), `""` for the
    /// default's: `None` when it has none of its own, whatever its runs
    /// fall back on (see [`MailRepo::end_run`]).
    fn variant_mail_settings(
        &self,
        space: SpaceId,
        variant: &str,
    ) -> impl Future<Output = StoreResult<Option<SpaceMail>>> + Send;

    /// Stores the settings of a space, or of one of its variants
    /// (`settings.variant`), replacing those it had; with two empty
    /// lists, removes them. `expected` is the revision the caller read, 0
    /// for none: `Conflict` when the stored one is another. `NotFound` if
    /// the space is gone. Returns the stored row, or `None` when they were
    /// removed.
    fn put_mail_settings(
        &self,
        settings: &SpaceMail,
        expected: i64,
    ) -> impl Future<Output = StoreResult<Option<SpaceMail>>> + Send;

    /// Writes the end of a run as `update_run` does and, in the same
    /// transaction, what `writes` asks: the retry, or else, with a list,
    /// one outbox row per entry of that list of the space's settings, due
    /// at once. Nothing is written to the outbox when the space has no
    /// such list, nor when the rows would take the space beyond
    /// [`crate::model::OUTBOX_PER_SPACE`] waiting.
    ///
    /// The run of a variant uses the variant's own settings. A variant
    /// without settings of its own uses the `on_failure` list of the
    /// default's for a failure, and sends nothing on success (C24). The
    /// rows name the run's variant.
    fn end_run(
        &self,
        run: &Run,
        expected: RunState,
        writes: &EndWrites,
    ) -> impl Future<Output = StoreResult<EndedRun>> + Send;

    /// As `end_run` for a run that is `running`, written as its holder
    /// (stage 5, C83): the end, its mail rows and its retry are written
    /// only while the run's row names `node`. [`Ended::NotMine`] when it
    /// names another member; nothing is written then. A run is never
    /// written by a member its row does not name. With `event`, that
    /// event is stored in the same transaction as the end (C133(3)).
    fn end_run_as(
        &self,
        run: &Run,
        writes: &EndWrites,
        node: &NodeId,
        event: Option<&Event>,
    ) -> impl Future<Output = StoreResult<Ended>> + Send;

    /// Writes one outbox row of the kind `follow_failed`, due at once: to
    /// the source owner `owner`, about `commit`, which following will not
    /// try again (stage 3a).
    fn enqueue_follow_mail(
        &self,
        space: SpaceId,
        owner: UserId,
        commit: &str,
        reason: ErrorCode,
        deployment: Option<DeploymentId>,
        now: Millis,
    ) -> impl Future<Output = StoreResult<()>> + Send;

    /// The outbox rows due at `now`, oldest first, at most `limit`.
    fn due_mail(
        &self,
        now: Millis,
        limit: u32,
    ) -> impl Future<Output = StoreResult<Vec<OutboxRow>>> + Send;

    /// The outbox rows of a run, oldest first.
    fn mail_of_run(&self, run: RunId) -> impl Future<Output = StoreResult<Vec<OutboxRow>>> + Send;

    /// Writes the run's `done` and `given_up` on every outbox row of the
    /// run that is left.
    fn mark_mail_done(
        &self,
        run: RunId,
        done: &[String],
        given_up: i64,
    ) -> impl Future<Output = StoreResult<()>> + Send;

    /// Deletes outbox rows: sent, or given up.
    fn delete_mail(&self, ids: &[MailId]) -> impl Future<Output = StoreResult<()>> + Send;

    /// Writes what an attempt left of outbox rows that are tried again:
    /// their attempts, when they are due next, and the run's `done` and
    /// `given_up`.
    fn postpone_mail(
        &self,
        ids: &[MailId],
        attempts: i64,
        next_attempt_at: Millis,
        done: &[String],
        given_up: i64,
    ) -> impl Future<Output = StoreResult<()>> + Send;

    /// What was counted for a space, or with `None` for the Hub, in the
    /// hour that starts at `hour`.
    fn mail_count(
        &self,
        space: Option<SpaceId>,
        hour: Millis,
    ) -> impl Future<Output = StoreResult<MailCount>> + Send;

    /// Adds `add` to the counts of a space, or of the Hub, for an hour,
    /// and returns them as they were before.
    fn add_mail_count(
        &self,
        space: Option<SpaceId>,
        hour: Millis,
        add: MailCount,
    ) -> impl Future<Output = StoreResult<MailCount>> + Send;

    /// Deletes the counts of hours that start before `hour`. Returns how
    /// many rows went.
    fn delete_mail_counts_before(
        &self,
        hour: Millis,
    ) -> impl Future<Output = StoreResult<u64>> + Send;

    /// Switches all mail from the Hub off or on for a user. Raises the
    /// user's revision when it changes. Returns the stored user.
    fn set_mail_off(
        &self,
        user: UserId,
        off: bool,
        now: Millis,
    ) -> impl Future<Output = StoreResult<User>> + Send;
}

/// The hooks of a space (webhooks, §2, §3, §10): run hooks and push hooks,
/// the hour's count of a run hook's calls, the poll mark of a push hook and
/// the secrets that `rotate-keys` seals again. The store holds the hash of
/// a run hook's secret and the sealed secret of a push hook; it never sees
/// a secret.
pub trait HookRepo: Send + Sync {
    /// Stores a hook, if the space exists ([`StoreError::NotFound`]
    /// otherwise) and has room: at most `max_run_hooks` run hooks (C18),
    /// and at most one push hook; the check and the write are one step.
    /// [`HookMade::TooMany`] writes nothing. A repeat of the id with the
    /// same content is `Made`; with other content, [`StoreError::Conflict`].
    fn insert_hook(
        &self,
        hook: &SpaceHook,
        max_run_hooks: u32,
    ) -> impl Future<Output = StoreResult<HookMade>> + Send;
    fn hook(&self, id: HookId) -> impl Future<Output = StoreResult<Option<SpaceHook>>> + Send;
    /// The run hook whose secret has this SHA-256, if any (C3).
    fn hook_by_secret_hash(
        &self,
        hash: &str,
    ) -> impl Future<Output = StoreResult<Option<SpaceHook>>> + Send;
    /// The hooks of a space, oldest first.
    fn hooks_of_space(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Vec<SpaceHook>>> + Send;
    /// The run hooks a person made, by space and label: for the list
    /// before a change of password (C21).
    fn run_hooks_of_user(
        &self,
        user: UserId,
    ) -> impl Future<Output = StoreResult<Vec<SpaceHook>>> + Send;
    /// Gives a hook a new secret and a creator (C22), in one conditional
    /// update. The hour's count, the last call and the creator's earlier
    /// expiry warning are cleared as far as the new secret makes them
    /// start again: `expiring_told` is 0. `None` when the hook is gone or
    /// is not of the kind the rotation's secret fits (a run hook has a
    /// hash, a push hook a sealed secret).
    fn rotate_hook(
        &self,
        id: HookId,
        rotation: &HookRotation,
    ) -> impl Future<Output = StoreResult<Option<SpaceHook>>> + Send;
    /// Deletes a hook; any hook, whoever made it. Returns it as it was, or
    /// `None` when it was not there.
    fn delete_hook(
        &self,
        id: HookId,
    ) -> impl Future<Output = StoreResult<Option<SpaceHook>>> + Send;
    /// Counts one authenticated call of a run hook in the clock hour that
    /// starts at `hour`, in one conditional update (§2 step 2): a new
    /// window when the hour changed, otherwise one more while the count is
    /// below `limit`. Of any number of calls at once, no more are counted
    /// than the limit allows, whichever node they reach.
    fn count_hook_call(
        &self,
        id: HookId,
        hour: Millis,
        limit: u32,
    ) -> impl Future<Output = StoreResult<HookCounted>> + Send;
    /// Writes what a call came to on the hook, at most once a second per
    /// hook (C10): nothing is written when the last write was less than
    /// 1,000 ms before `now`. Returns whether it was written.
    fn record_hook_outcome(
        &self,
        id: HookId,
        outcome: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// The run hooks that expire at or before `until` and have not been
    /// told of it (C33), soonest first.
    fn run_hooks_expiring(
        &self,
        until: Millis,
    ) -> impl Future<Output = StoreResult<Vec<SpaceHook>>> + Send;
    /// Marks a hook as told of its expiry, if it was not: one winner, whoever
    /// looks (§9). Returns whether this call did.
    fn tell_hook_expiring(&self, id: HookId) -> impl Future<Output = StoreResult<bool>> + Send;

    /// Asks for an early poll of the space's source (C7, C26): sets
    /// `sources.poll_requested_at` to `now` in one update that changes it
    /// only when it is empty. Never changes `sources.revision` (C23).
    fn request_poll(
        &self,
        space: SpaceId,
        now: Millis,
    ) -> impl Future<Output = StoreResult<PollMarked>> + Send;
    /// Takes the mark for the follower (C26): when the space's source has
    /// a mark and `early_polled_at` is empty or at least `gap` before
    /// `now`, clears the mark and writes `early_polled_at = now`, in one
    /// update that never changes `sources.revision` (C23). Returns whether
    /// it did.
    fn claim_early_poll(
        &self,
        space: SpaceId,
        now: Millis,
        gap: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;

    /// Every push hook, for sealing their secrets again.
    fn sealed_hooks(&self) -> impl Future<Output = StoreResult<Vec<SpaceHook>>> + Send;
    /// Replaces a push hook's sealed secret if it is still sealed with
    /// `old_key_id`. Nothing else of the row changes. Returns whether it
    /// did.
    fn reseal_hook(
        &self,
        id: HookId,
        old_key_id: &str,
        key_id: &str,
        ciphertext: &[u8],
    ) -> impl Future<Output = StoreResult<bool>> + Send;
}

/// A space's notification and its outbox (webhooks, §4, §10).
pub trait NotifyRepo: Send + Sync {
    fn notify(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Option<SpaceNotify>>> + Send;
    /// Stores the settings of a space's notification: the address, the
    /// signing secret, `on`, `set_by`, `owner_id` and `suspended`, as given.
    /// `expected` is the revision the caller read, 0 for none; the stored
    /// one being another is [`StoreError::Conflict`]. [`StoreError::NotFound`]
    /// if the space is gone. The wait, the counts and the last outcome of
    /// a row that exists stay unless `wait` is [`NotifyWait::Reset`], which
    /// starts the wait over. Returns the row as stored.
    fn put_notify(
        &self,
        notify: &SpaceNotify,
        expected: i64,
        wait: NotifyWait,
    ) -> impl Future<Output = StoreResult<SpaceNotify>> + Send;
    /// Removes the notification and the space's waiting rows, in one
    /// transaction, if `expected` is the stored revision and `created_at`
    /// together (`None`: any): revisions start again at 1 when one is set
    /// after a clear, so the revision alone cannot tell a new notification
    /// from the one a reader saw. Returns whether there was one;
    /// [`StoreError::Conflict`] on another.
    fn clear_notify(
        &self,
        space: SpaceId,
        expected: Option<(i64, Millis)>,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// Writes one outbox row for `space` and makes room for it by the caps
    /// of C29, all in one transaction: nothing is written, and nothing
    /// dropped, when the space has no notification or it is suspended.
    /// Otherwise, while the space, its owner or the Hub holds `caps` rows,
    /// the oldest row of the space (the space's own cap, or the dead
    /// space's), or of the owner's or the Hub's space that holds the most,
    /// is dropped and counted on that space's notification. The owner's cap
    /// drops from the owner's fullest space, which is not always the space
    /// written to: a busy space does not push out the rows of a quiet one of
    /// the same owner only because it wrote last (a choice of W1 where the
    /// design says "the oldest row"; ties go to the oldest row).
    fn enqueue_notify(
        &self,
        space: SpaceId,
        event: &str,
        payload: &str,
        now: Millis,
        caps: &NotifyCaps,
    ) -> impl Future<Output = StoreResult<NotifyEnqueued>> + Send;
    /// Writes one outbox row of the event `test` for `space` (§4), in one
    /// transaction, as [`NotifyRepo::enqueue_notify`] does: nothing is
    /// written when the space has no notification or it is suspended. The
    /// body is made here, from `facts`, with the row's own id as its
    /// delivery id.
    fn enqueue_notify_test(
        &self,
        space: SpaceId,
        facts: &NotifyFacts,
        now: Millis,
    ) -> impl Future<Output = StoreResult<NotifyEnqueued>> + Send;
    /// Writes the notification of the end of `deployment`, as stored, when
    /// it succeeded or failed and the space's notification wants it, unless
    /// a row waits for it already: for an end that a sweep of the database
    /// wrote (a member declared gone, a succession at a join), which wrote
    /// no row. Returns the rows dropped to make room.
    fn enqueue_deployment_notify(
        &self,
        deployment: openseat_types::id::DeploymentId,
        facts: &NotifyFacts,
    ) -> impl Future<Output = StoreResult<Vec<(SpaceId, openseat_types::api::hooks::NotifyCap)>>> + Send;
    /// Says that the event `told` is recorded for `space` in the clock hour
    /// of `now`: one conditional update, so that of any number of callers,
    /// on any node, one is told `true` per space, event and hour. `false`
    /// too when the space has no notification.
    fn tell_notify(
        &self,
        space: SpaceId,
        told: NotifyTold,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// A space's waiting rows, oldest first.
    fn notify_rows(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Vec<NotifyRow>>> + Send;
    /// The spaces that have rows, are not suspended and whose
    /// `next_attempt_at` is at or before `now`, the one whose oldest waiting
    /// row is oldest first, at most `limit`; only the spaces of `lane`, or
    /// of both when it is `None`.
    fn due_notify_spaces(
        &self,
        now: Millis,
        lane: Option<crate::model::NotifyLane>,
        limit: u32,
    ) -> impl Future<Output = StoreResult<Vec<DueNotify>>> + Send;
    /// The three records of a send (`notify_delivered`, `notify_retry`,
    /// `notify_give_up`) take the revision of the notification the sender read
    /// and write nothing, answering `false`, when it is another one now: a late
    /// record cannot mark a new receiver dead or proven.
    ///
    /// A delivered row (C15): deletes it by id, and sets the space's
    /// `failures` and `dead` to 0, `delivered_once` to 1, the next try due
    /// at once and the last outcome. The space's wait is written whether or
    /// not the row was still there (it may have been dropped meanwhile).
    /// Returns whether the row was there.
    fn notify_delivered(
        &self,
        space: SpaceId,
        revision: i64,
        row: DeliveryId,
        outcome: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// A row that stays for another try: adds an attempt to it, one to the
    /// space's `failures`, sets its `next_attempt_at` and the last outcome.
    fn notify_retry(
        &self,
        space: SpaceId,
        revision: i64,
        row: DeliveryId,
        next_attempt_at: Millis,
        outcome: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// A row given up: deletes it, and adds one to the space's `given_up`
    /// and `failures`, marks it `dead`, sets `next_attempt_at` and the last
    /// outcome. The space's wait is written whether or not the row was
    /// still there. Returns whether it was.
    fn notify_give_up(
        &self,
        space: SpaceId,
        revision: i64,
        row: DeliveryId,
        next_attempt_at: Millis,
        outcome: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// Gives up every row written at or before `written_before`, whatever
    /// the space's wait (C15, 24 hours): per space, the rows are deleted,
    /// its `given_up` goes up by their number, and it is marked `dead` with
    /// `outcome`. Returns the spaces and how many rows of each.
    fn give_up_old_notify_rows(
        &self,
        written_before: Millis,
        outcome: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Vec<(SpaceId, i64)>>> + Send;
    /// Every notification, for sealing its address and secret again.
    fn sealed_notifications(&self) -> impl Future<Output = StoreResult<Vec<SpaceNotify>>> + Send;
    /// Replaces a notification's sealed address (`which` = `Address`) or
    /// signing secret (`Secret`) if it is still sealed with `old_key_id`.
    /// Neither the revision nor anything else of the row changes. Returns
    /// whether it did.
    fn reseal_notify(
        &self,
        space: SpaceId,
        which: NotifySealed,
        old_key_id: &str,
        key_id: &str,
        ciphertext: &[u8],
    ) -> impl Future<Output = StoreResult<bool>> + Send;
}

/// Sign-ins through SAML providers (stage 3c, §1.4, §1.6 check 11).
pub trait SamlRepo: Send + Sync {
    /// Inserts a waiting sign-in. Where a cap of `caps` is reached by the
    /// unexpired ones at its `created_at`, waiting sign-ins are deleted to
    /// make room first: the oldest of its `client_net`, else of its
    /// `client_prefix`, else of the `client_prefix` with the most. Returns
    /// how many were deleted.
    fn insert_saml_request(
        &self,
        request: &SamlRequest,
        caps: SamlCaps,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
    /// The waiting sign-in with this key, expired or not.
    fn saml_request(
        &self,
        key: &str,
    ) -> impl Future<Output = StoreResult<Option<SamlRequest>>> + Send;
    /// Counts one refused response of the waiting sign-in `key`, and
    /// deletes it once `max` are counted. `true` when it was deleted.
    fn count_saml_refusal(
        &self,
        key: &str,
        max: u32,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// Claims the waiting sign-in: deletes it, if it still waits at `now`
    /// for `provider_id`. `false` when it no longer waits.
    fn claim_saml_request(
        &self,
        key: &str,
        provider_id: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// In one transaction: records the assertion's id for the provider
    /// until `replay_until`, which must be new, and inserts `session`, if
    /// given. On [`SamlFinish::Replayed`], nothing changes.
    fn finish_saml_sign_in(
        &self,
        provider_id: &str,
        assertion_id: &str,
        replay_until: Millis,
        session: Option<&Session>,
        now: Millis,
    ) -> impl Future<Output = StoreResult<SamlFinish>> + Send;
    /// Deletes waiting sign-ins and assertion records that expired at or
    /// before `now`. Returns how many rows.
    fn delete_expired_saml_rows(
        &self,
        now: Millis,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
}

/// What sign-in with host accounts needs (stage 3c, S3C-20 and S3C-21).
pub trait HostAccountRepo: Send + Sync {
    /// Counts one sign-in attempt under each of `keys` (a name, an address
    /// and the policy of that count), in one step: either every count is
    /// taken or none is. None is taken while any row has used its free
    /// failures and `now` is before its `next_allowed_at`; the answer then
    /// names the row whose delay ends last. Otherwise each row is counted
    /// as [`TokenRepo::reserve_login_attempt`] counts one.
    fn reserve_login_attempts(
        &self,
        keys: &[(String, IpAddr, AttemptPolicy)],
        now: Millis,
    ) -> impl Future<Output = StoreResult<LoginReservations>> + Send;
    /// The identities of `provider` whose subject begins with `prefix` or
    /// ends with `suffix`, compared exactly; oldest first. A host identity's
    /// subject is `<uid>:<name>`, so this finds the same uid under another
    /// name and the same name under another uid.
    fn identities_conflicting(
        &self,
        provider: &str,
        prefix: &str,
        suffix: &str,
    ) -> impl Future<Output = StoreResult<Vec<Identity>>> + Send;
}

/// Variants that left their space's settings (stage 3d, C9, C30).
pub trait VariantRepo: Send + Sync {
    /// The variants of a space that left its settings, by name.
    fn gone_variants(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Vec<GoneVariant>>> + Send;

    /// Deletes what is kept of each variant that left its settings
    /// [`crate::model::VARIANT_KEPT_MS`] or longer before `now`: its
    /// outputs, its current output, its mail settings and its record. A
    /// variant that is in its space's settings again loses only its
    /// record. A variant with output or mail settings, not in the
    /// settings and with no record, which a Hub before the seven days
    /// left, is recorded as gone at `now`. Returns what was deleted; the
    /// files of the outputs are the caller's to remove. A store that
    /// purges one space at a time returns what it purged even when a
    /// later space fails, and gives the error only when nothing was
    /// purged; the space that failed is purged at a later call. A space
    /// whose owner is not known is left as it is.
    fn purge_gone_variants(
        &self,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Vec<PurgedVariant>>> + Send;
}

/// Backends and what each space, version, run and environment runs on
/// (stage 4). A backend is named by its name; the rows that name one have
/// no declared key to `backends`, so that they outlive its entry.
pub trait BackendRepo: Send + Sync {
    /// Records each configured backend, as (name, kind), that the store
    /// does not know yet, in the state `open`. Returns the names the store
    /// records with another kind; changes nothing else.
    fn sync_backends(
        &self,
        configured: &[(String, String)],
        now: Millis,
    ) -> impl Future<Output = StoreResult<Vec<KindClash>>> + Send;
    /// What a start records of the backends, in one transaction, before
    /// anything reads a backend (C59, C60):
    ///
    /// 1. A default recorded as `closed` refuses (`DefaultClosed`).
    /// 2. When no backend is recorded yet and rows of before the upgrade
    ///    have none (spaces that have a deployment, versions,
    ///    environments), they are all given to the default, with each
    ///    approval by a space's owner, and the event `backend.assigned`
    ///    (`backend`, `spaces`) is stored. When spaces wait and the default
    ///    may not take them, it refuses (`SpacesWait`).
    /// 3. The configured backends the store does not know are recorded,
    ///    `open`; a name recorded with another kind refuses (`Clash`).
    /// 4. Every environment that still has no backend is given the
    ///    default (C124(4)); when there was one, the event
    ///    `backend.assigned` (`backend`, `environments`) is stored
    ///    (C129(4)).
    ///
    /// A refusal, an error or a stop at any point changes nothing, so the
    /// next start decides again.
    fn record_backends_at_start(
        &self,
        start: BackendsAtStart<'_>,
    ) -> impl Future<Output = StoreResult<AtStart>> + Send;
    /// `openseat-hub backend assign`: in one transaction, gives the rows of
    /// before the upgrade to `name`, as step 2 of
    /// [`BackendRepo::record_backends_at_start`] does, and stores the event
    /// `backend.assigned` with `by`. `None`, and nothing changed, once any
    /// backend is recorded: a start has made the assignment then.
    /// `Some(spaces)` otherwise; no event when nothing was assigned.
    fn assign_before_first_start(
        &self,
        name: &str,
        by: Option<&str>,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Option<u64>>> + Send;
    /// Every recorded backend, by name.
    fn backends(&self) -> impl Future<Output = StoreResult<Vec<BackendRow>>> + Send;
    /// The recorded state of a backend; `None` when it is not recorded.
    fn backend_state(
        &self,
        name: &str,
    ) -> impl Future<Output = StoreResult<Option<BackendState>>> + Send;
    /// Stores a backend's state. [`StoreError::NotFound`] when it is not
    /// recorded; [`StoreError::Invalid`], and nothing stored, for
    /// [`BackendState::Missing`], which is shown and never stored. Returns
    /// the row as stored.
    fn set_backend_state(
        &self,
        name: &str,
        state: BackendState,
        by: Option<UserId>,
        now: Millis,
    ) -> impl Future<Output = StoreResult<BackendRow>> + Send;
    /// How many spaces have a deployment and no backend.
    fn unassigned(&self) -> impl Future<Output = StoreResult<u64>> + Send;
    /// Assigns `name`, in one step, to every space that has a deployment
    /// and no backend, to every version and environment with no backend,
    /// and to every approval by a space's owner with no backend whose
    /// space then has `name`. Rows that have a backend are left alone.
    /// Returns how many spaces it assigned.
    fn assign_unassigned(
        &self,
        name: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
    /// A space's backend; `None` when it has none or does not exist.
    fn space_backend(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Option<String>>> + Send;
    fn version_backend(
        &self,
        version: VersionId,
    ) -> impl Future<Output = StoreResult<Option<String>>> + Send;
    /// The backend of a run: its version's.
    fn run_backend(&self, run: RunId) -> impl Future<Output = StoreResult<Option<String>>> + Send;
    /// The backend of the environment with this key.
    fn environment_backend(
        &self,
        key: &str,
    ) -> impl Future<Output = StoreResult<Option<String>>> + Send;
    /// Writes a space's backend when it has none. Returns the backend
    /// recorded, which is another name when one was recorded before.
    /// [`StoreError::NotFound`] when the space does not exist.
    fn record_space_backend(
        &self,
        space: SpaceId,
        name: &str,
    ) -> impl Future<Output = StoreResult<String>> + Send;
    /// Moves a space from `from` to `to`. [`StoreError::Conflict`] when its
    /// backend is not `from`, [`StoreError::NotFound`] when it does not
    /// exist, and [`StoreError::Invalid`] when it mounts a volume that `to`
    /// does not keep: one of another kind, or of another `podman` backend
    /// (GX-24).
    fn set_space_backend(
        &self,
        space: SpaceId,
        from: &str,
        to: &str,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Stores `space` as [`SpaceRepo::update_space`] does and, in the same
    /// step, moves its backend from `from` to `to`: the activation of a
    /// move (C57). Nothing is stored when either part is refused:
    /// [`StoreError::Conflict`] when the space's backend is not `from`, or
    /// when its revision is not the one given; [`StoreError::NotFound`]
    /// when the space does not exist. The backend is checked first: a
    /// space on another backend is `Conflict` whatever its revision. A space
    /// with mounts is refused as in [`BackendRepo::set_space_backend`].
    ///
    /// It never runs beside a deployment's activation of the same space,
    /// another move's, or a delete of the space: each waits for the other
    /// (SQLite has one writer; Postgres takes the space's row lock first).
    fn update_space_moved(
        &self,
        space: &Space,
        from: &str,
        to: &str,
    ) -> impl Future<Output = StoreResult<Space>> + Send;
    /// Gives the queued runs of a space that wait for a version not on
    /// `to` the version `version`, numbered `number`, at `now`: the runs
    /// queued before or during a move start after it, on its target, with
    /// the version active there (C114). A run of a deployment's render
    /// keeps its own. Answers how many runs were changed; a space with
    /// none changes nothing. Repeating it changes nothing more.
    fn move_queued_runs(
        &self,
        space: SpaceId,
        to: &str,
        version: VersionId,
        number: i64,
        now: Millis,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
    /// The spaces on a backend, by id.
    fn spaces_on(&self, name: &str) -> impl Future<Output = StoreResult<Vec<SpaceId>>> + Send;
    /// How many spaces each backend has; a backend with none is left out.
    fn space_counts(&self) -> impl Future<Output = StoreResult<BTreeMap<String, u64>>> + Send;
    /// Stores what a backend established, in place of what it had.
    fn record_protections(
        &self,
        check: &ProtectionCheck,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    fn protections(
        &self,
        name: &str,
    ) -> impl Future<Output = StoreResult<Option<ProtectionCheck>>> + Send;
}

/// Rebuilds of spaces (stage 4). At most one is running.
pub trait RebuildRepo: Send + Sync {
    /// Stores a rebuild and its spaces in one step. `false`, and nothing
    /// stored, when another rebuild is running, also when two callers
    /// start one at once: the one that comes second gets `false`, never
    /// an error. A rebuild that is not running is stored all the same.
    /// Safe to repeat, as an insert: the same id with the same content is
    /// `true`, with other content [`StoreError::Conflict`]. Nothing is
    /// stored, and the error is [`StoreError::Conflict`] when a space's
    /// row names another rebuild, [`StoreError::NotFound`] when a space
    /// does not exist, and [`StoreError::NameTaken`] when a space or a
    /// position is given twice.
    fn insert_rebuild(
        &self,
        rebuild: &RebuildRow,
        spaces: &[RebuildSpaceRow],
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// A rebuild with its spaces in order.
    fn rebuild(
        &self,
        id: RebuildId,
    ) -> impl Future<Output = StoreResult<Option<(RebuildRow, Vec<RebuildSpaceRow>)>>> + Send;
    /// The running rebuild, if there is one.
    fn running_rebuild(
        &self,
    ) -> impl Future<Output = StoreResult<Option<(RebuildRow, Vec<RebuildSpaceRow>)>>> + Send;
    /// Stores the state, phase, deployment and reason of one space of a
    /// rebuild, and moves the rebuild's `updated_at` to `now` and its
    /// revision on. A rebuild that is over keeps its spaces as they are,
    /// but for one case: a space that had not ended (`waiting` or
    /// `deploying`) takes its end (`succeeded`, `failed` or `skipped`),
    /// which is how the deployment under way at a cancellation is
    /// recorded, and a space that is `deploying` stays so with another
    /// phase, which is how a move under way at a cancellation goes on to
    /// its end (C57). [`StoreError::NotFound`] when the row does not
    /// exist, [`StoreError::Conflict`] for any other change to a rebuild
    /// that is over.
    fn update_rebuild_space(
        &self,
        row: &RebuildSpaceRow,
        now: Millis,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Ends a running rebuild in `state`, which is not `running`.
    /// [`StoreError::Conflict`] when it is not running or `state` is
    /// `running`, [`StoreError::NotFound`] when it does not exist.
    fn finish_rebuild(
        &self,
        id: RebuildId,
        state: RebuildState,
        now: Millis,
    ) -> impl Future<Output = StoreResult<RebuildRow>> + Send;
    /// Ends a running rebuild in `state` and, in the same step, gives each
    /// of its spaces still `waiting` the end `waiting` (`skipped` or
    /// `failed`) with `reason`. A space that is `deploying` keeps its
    /// state: its deployment records its end. Returns the rebuild with its
    /// spaces as stored. [`StoreError::Conflict`] when it is not running,
    /// when `state` is `running`, or when `waiting` is not `skipped` or
    /// `failed`; [`StoreError::NotFound`] when it does not exist.
    fn end_rebuild(
        &self,
        id: RebuildId,
        state: RebuildState,
        waiting: RebuildSpaceState,
        reason: &str,
        now: Millis,
    ) -> impl Future<Output = StoreResult<(RebuildRow, Vec<RebuildSpaceRow>)>> + Send;
    /// The rebuilds that are over and still have a space `waiting` or
    /// `deploying`, oldest first, each with its spaces in order. A Hub
    /// that stopped at the wrong moment leaves such rows; the next one
    /// gives them their end.
    fn unsettled_rebuilds(
        &self,
    ) -> impl Future<Output = StoreResult<Vec<(RebuildRow, Vec<RebuildSpaceRow>)>>> + Send;
    /// The rebuild made next after `rebuild`: the oldest by creation time
    /// and then by id, without its spaces. `None` when there is none.
    fn next_rebuild(
        &self,
        rebuild: &RebuildRow,
    ) -> impl Future<Output = StoreResult<Option<RebuildRow>>> + Send;
}

/// What the Hub found in images (stage 4.3, C81): one row per backend and
/// image id (C125(6)).
pub trait ImageRepo: Send + Sync {
    /// Records an image id found on `image.backend`. The first record of
    /// an id on a backend is kept as it is but for `checked_at`, `state`
    /// and `reason`, which a later record replaces: the name, the
    /// platform, the interpreters and the tools stay as they were when the
    /// id was first seen there.
    fn record_image(&self, image: &ImageRow) -> impl Future<Output = StoreResult<()>> + Send;
    /// The images found on a backend, in the order they were first seen.
    fn images(&self, backend: &str) -> impl Future<Output = StoreResult<Vec<ImageRow>>> + Send;
    /// One image id's row on a backend.
    fn image(
        &self,
        backend: &str,
        image_id: &str,
    ) -> impl Future<Output = StoreResult<Option<ImageRow>>> + Send;
    /// What refers to the image id (C141(4)): the stored versions on it,
    /// the spaces whose active version is on it, and the environment rows
    /// built on it.
    fn image_use(&self, image_id: &str) -> impl Future<Output = StoreResult<ImageUseCount>> + Send;
    /// Every image id a stored version or an environment row refers to,
    /// once each, in order (piece 4.3-I): the ids whose keep tag the kind
    /// keeps (§5).
    fn images_needed(&self) -> impl Future<Output = StoreResult<Vec<String>>> + Send;
    /// Whether any version is stored (C141(2)): an empty list of ids
    /// needed while versions exist is not taken as "nothing is needed".
    fn versions_stored(&self) -> impl Future<Output = StoreResult<bool>> + Send;
    /// Removes the rows of `backend` whose image is gone from the host
    /// (its id is not in `on_host`) and that no version and no
    /// environment refers to, in one step; answers how many went
    /// (C125(6)). The kind calls it after it listed the host's images
    /// (piece 4.3-I); with `on_host` empty, for an entry that left the
    /// configuration, every row nothing refers to goes with it.
    fn forget_images(
        &self,
        backend: &str,
        on_host: &[String],
    ) -> impl Future<Output = StoreResult<u64>> + Send;
}

/// The instances of a remote kind and where each Hub member runs (stage 6,
/// piece 6.1-B; §6, C32, C33).
pub trait RemoteRepo: Send + Sync {
    /// Records an instance before its pod is made. `false` when the id is
    /// already stored: an id is used once.
    fn insert_remote_instance(
        &self,
        row: &RemoteInstance,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// As [`RemoteRepo::insert_remote_instance`], counted against the
    /// backend's limits in the same transaction (stage 6, C37): the open
    /// rows of `row.backend`, of every kind and every member, with the
    /// memory each was inserted with, and `room.memory` for this one.
    /// [`Inserted::Full`], and nothing stored, when the row would pass
    /// `room.max_instances` or `room.max_memory`.
    ///
    /// On PostgreSQL the transaction takes its locks in the one order of
    /// C37: the space's row (shared), then the space's placement row
    /// (when there is one; none is made), then the backend's record last
    /// (`remote_capacity`, made if absent). A claim of a place takes the
    /// first two in the same order and never the third, so no two of
    /// these wait on each other. SQLite has one writer.
    fn insert_counted_remote_instance(
        &self,
        row: &RemoteInstance,
        room: &Room,
    ) -> impl Future<Output = StoreResult<Inserted>> + Send;
    fn remote_instance(
        &self,
        id: &InstanceId,
    ) -> impl Future<Output = StoreResult<Option<RemoteInstance>>> + Send;
    /// The rows of a backend (of every backend with `None`), those not
    /// closed only with `open_only`, whichever member holds them; oldest
    /// first. A listed row is without `sent_pod`: the column is large, no
    /// listing needs it, and [`RemoteRepo::remote_instance`] reads it.
    fn remote_instances(
        &self,
        backend: Option<&str>,
        open_only: bool,
    ) -> impl Future<Output = StoreResult<Vec<RemoteInstance>>> + Send;
    /// Makes one change to an instance's row ([`RemoteChange`]): the
    /// columns of that change only, under its own condition, in one
    /// statement. The row must be held by `member_id` with `epoch` and must
    /// not be closed: a closed row is final. `false` when nothing was
    /// written, whichever condition failed.
    fn change_remote_instance(
        &self,
        id: &InstanceId,
        member_id: &str,
        epoch: i64,
        change: &RemoteChange,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// Gives an instance to a new holder with a higher epoch, in one step
    /// (C32): `Some` with the stored row when the row was still held by
    /// `from` (its member and its epoch, as the taker read them) and the
    /// stored epoch was lower; `None` when it was not, or the row is gone
    /// or closed. A row another holder took since it was read is never
    /// taken from that holder (C67 (7)), whatever the epochs.
    fn take_remote_instance(
        &self,
        id: &InstanceId,
        from: (&str, i64),
        member_id: &str,
        owner_name: &str,
        epoch: i64,
    ) -> impl Future<Output = StoreResult<Option<RemoteInstance>>> + Send;
    /// The highest epoch any row holds (0 with none).
    fn highest_remote_epoch(&self) -> impl Future<Output = StoreResult<i64>> + Send;
    /// Removes the rows closed before `ended_before`; how many went.
    fn delete_ended_remote_instances(
        &self,
        ended_before: Millis,
    ) -> impl Future<Output = StoreResult<u64>> + Send;
    /// Records where a member runs; its one row is replaced.
    fn set_member_pod(&self, row: &MemberPod) -> impl Future<Output = StoreResult<()>> + Send;
    fn member_pod(
        &self,
        member_id: &str,
    ) -> impl Future<Output = StoreResult<Option<MemberPod>>> + Send;
    /// What a backend records of the sweep of pods without a row (C35);
    /// `None` when it has recorded nothing yet.
    fn remote_sweep(
        &self,
        backend: &str,
    ) -> impl Future<Output = StoreResult<Option<RemoteSweep>>> + Send;
    /// Records it; the backend's one row is replaced.
    fn set_remote_sweep(&self, row: &RemoteSweep) -> impl Future<Output = StoreResult<()>> + Send;
}

/// What deletions and moves still have to remove (C126): rows of their
/// own, written in the same step as the change that leaves them, and each
/// deleted once what it names is gone.
pub trait RemainsRepo: Send + Sync {
    /// Deletes a space with everything [`SpaceRepo::delete_space_cascade`]
    /// deletes and, in the same transaction, stores `event` (an event
    /// already stored is kept), the rows of `remains`, and the rows it makes
    /// from the rows it deletes (C131(1), (9)): one `files` row of the
    /// space with the ids of its deployments and runs (their logs), and one
    /// `environment` row for each private environment of the space, on its
    /// backend (empty when the environment has none); and, when the space
    /// holds a container-side id and no row of its data is stored or in
    /// `remains`, one `data` row on the backend recorded for the space
    /// (empty when none is), so that an id being released always has a row
    /// of data (C132(1)). Each made with the
    /// space's stored name and `event`'s time. The space's id, if any, is
    /// being released from then on. A row that names what a
    /// stored row names already is not written again: the stored row is
    /// kept as it is. `false`, and nothing written, when the space does not
    /// exist; [`StoreError::Conflict`], and nothing written, when its
    /// revision is not `revision`.
    fn delete_space_leaving(
        &self,
        id: SpaceId,
        revision: i64,
        remains: &[Remain],
        event: &Event,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// Stores a row of remains. `false`, and the stored row kept as it is,
    /// when a row names the same thing already.
    fn insert_remain(&self, remain: &Remain) -> impl Future<Output = StoreResult<bool>> + Send;
    /// At most `limit` rows, the one tried longest ago first; rows never
    /// tried come before all others, the oldest first.
    fn list_remains(&self, limit: u32) -> impl Future<Output = StoreResult<Vec<Remain>>> + Send;
    /// The rows of one space, in the order of [`RemainsRepo::list_remains`].
    fn remains_of(&self, space: SpaceId) -> impl Future<Output = StoreResult<Vec<Remain>>> + Send;
    /// Notes a look at the row that names what `remain` names: one more
    /// try, at `at`, with `error`, also when the row only waits (C131(4)).
    /// [`StoreError::NotFound`] when there is no such row.
    fn note_remain_try(
        &self,
        remain: &Remain,
        at: Millis,
        error: &str,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Deletes the row that names what `remain` names: what it named is
    /// gone. `false` when there was none. In the same transaction, when
    /// the row deleted was a `data` row, the space is gone, its
    /// container-side id is being released and no `data` row of the space
    /// is left, the id is released: it may be given again (C125(1),
    /// C132(1)). This is the only release of an id. A deletion that fails,
    /// or finds no row, releases nothing.
    fn delete_remain(&self, remain: &Remain) -> impl Future<Output = StoreResult<bool>> + Send;
    /// Stores a space's row of a rebuild as
    /// [`RebuildRepo::update_rebuild_space`] does and, in the same
    /// transaction, stores the rows of `written` (a stored row that names
    /// the same thing is kept) and deletes the rows that name what the rows
    /// of `ended` name (C131(2)): a move writes the rows for the places it
    /// is about to put data on and to leave with the phase that begins it,
    /// and ends the row of a place that became the space's own with the
    /// phase that says so. The errors are those of `update_rebuild_space`,
    /// and then nothing is written or deleted.
    fn update_rebuild_space_remains(
        &self,
        row: &RebuildSpaceRow,
        now: Millis,
        written: &[Remain],
        ended: &[Remain],
    ) -> impl Future<Output = StoreResult<()>> + Send;
}

/// The galaxies, and who is in them (§11 of the design of galaxies).
///
/// A member's row whose account or group is gone (an older release does not
/// remove it) is nobody: no read shows it and no count counts it.
///
/// Every write of a member decides under the galaxy's lock, so that two of
/// them follow one another, and moves the galaxy's `control_revision`
/// (GX-62). It leaves the galaxy's `revision`, which is that of what
/// [`GalaxyRepo::update_galaxy`] writes.
pub trait GalaxyRepo: Send + Sync {
    /// Makes a galaxy and its first owner in one transaction: a user who
    /// holds `owner` ([`StoreError::Invalid`] for any other member).
    /// Refused with [`StoreError::TooMany`] when there are `max` galaxies,
    /// [`StoreError::NameTaken`] for the name of another,
    /// [`StoreError::AddressTaken`] when a space's name or an alias begins
    /// with the name and `--` (GX-77), and [`StoreError::NotFound`] when
    /// the account does not exist. The owner's revision is stored as the
    /// galaxy's control revision, which is at least 1.
    fn insert_galaxy(
        &self,
        galaxy: &Galaxy,
        owner: &GalaxyMember,
        max: u32,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    fn galaxy(&self, id: GalaxyId) -> impl Future<Output = StoreResult<Option<Galaxy>>> + Send;
    fn galaxy_by_name(
        &self,
        name: &str,
    ) -> impl Future<Output = StoreResult<Option<Galaxy>>> + Send;
    /// All galaxies, by name.
    fn list_galaxies(&self) -> impl Future<Output = StoreResult<Vec<Galaxy>>> + Send;
    /// Stores the title, the description, the settings and the bounds, if
    /// `galaxy.revision` is the stored one, and answers the row as stored.
    /// The name and the control revision are not written.
    fn update_galaxy(&self, galaxy: &Galaxy) -> impl Future<Output = StoreResult<Galaxy>> + Send;
    /// Deletes the galaxy if `revision` is the stored one, with its members.
    /// [`StoreError::InUse`] with a space or a volume of any state in it.
    /// Deleting a galaxy that does not exist succeeds.
    fn delete_galaxy(
        &self,
        id: GalaxyId,
        revision: i64,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// What the galaxy has now, its volumes of any state. All zeros for a
    /// galaxy that does not exist.
    fn galaxy_counts(&self, id: GalaxyId)
    -> impl Future<Output = StoreResult<GalaxyCounts>> + Send;
    /// The members: the users first, then the groups, each by id.
    fn galaxy_members(
        &self,
        id: GalaxyId,
    ) -> impl Future<Output = StoreResult<Vec<GalaxyMember>>> + Send;
    /// Makes the one row of the principal, or gives it another role, and
    /// answers it as stored. `expected` is the revision read of the member,
    /// 0 for none: the row must not exist then, and must exist with that
    /// revision otherwise. `role_revision` is the revision read of the
    /// role; `updated_at` is the moment of the write. The store sets
    /// `revision` and `direct_owner`, and a row that is there keeps its id.
    /// The role it has already writes nothing.
    ///
    /// A change of a member raises its revision by one. A new one begins at
    /// the control revision that its write gives the galaxy, which is above
    /// every revision a member of the galaxy ever had: what was read of a
    /// member that was removed never fits one that was added again.
    ///
    /// [`StoreError::NotFound`] for a galaxy, a principal or a role that
    /// does not exist, [`StoreError::Conflict`] when the member or the role
    /// changed since it was read, [`StoreError::TooMany`] for a new member of a galaxy with
    /// `MAX_GALAXY_MEMBERS`, and [`StoreError::LastOwner`] when it takes
    /// `owner` from the last enabled account that holds it directly.
    fn put_galaxy_member(
        &self,
        member: &GalaxyMember,
        expected: i64,
        role_revision: i64,
    ) -> impl Future<Output = StoreResult<GalaxyMember>> + Send;
    /// Removes a member; false when there is none. [`StoreError::Conflict`]
    /// when its revision is not `expected`, and [`StoreError::LastOwner`]
    /// for the last enabled account that holds `owner` directly.
    ///
    /// The offers of the galaxy's spaces that the account made end in the
    /// same transaction, each with its event. One that is being stored at
    /// the same moment may stay: whoever accepts asks for its maker again.
    fn delete_galaxy_member(
        &self,
        galaxy: GalaxyId,
        principal: Principal,
        expected: i64,
        now: Millis,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
    /// The keys of the galaxy roles of the account, its own and its
    /// groups', by galaxy and key, each once.
    fn galaxy_roles_of_user(
        &self,
        user: UserId,
    ) -> impl Future<Output = StoreResult<Vec<(GalaxyId, String)>>> + Send;
    /// The key of the galaxy role that the group holds in each galaxy it is
    /// a member of, by galaxy.
    fn galaxy_roles_of_group(
        &self,
        group: GroupId,
    ) -> impl Future<Output = StoreResult<Vec<(GalaxyId, String)>>> + Send;
    /// The galaxies with no enabled account that holds `owner` directly, by
    /// name.
    fn ownerless_galaxies(
        &self,
    ) -> impl Future<Output = StoreResult<Vec<(GalaxyId, GalaxyName)>>> + Send;
    /// The names and aliases of spaces that begin with a galaxy's name and
    /// `--`, in order. The store writes none (GX-77), but a node of an older
    /// release, started beside this one, can.
    fn names_with_a_galaxys_prefix(&self) -> impl Future<Output = StoreResult<Vec<String>>> + Send;
    /// Inserts a space that a galaxy owns, as [`SpaceRepo::insert_space`]
    /// does, with a `collaborator` rule of its creator that is bound to the
    /// galaxy, in one transaction. `space.owner` is the galaxy
    /// ([`StoreError::Invalid`] otherwise).
    ///
    /// [`StoreError::NotFound`] for a galaxy or an account that does not
    /// exist, and [`StoreError::AtLimit`] when the galaxy has its
    /// `max_spaces`, counted under the galaxy's lock. The external name is
    /// one of the galaxy's: another galaxy or an account may have the same.
    /// A name that begins with a galaxy's and `--` is refused in that galaxy
    /// too.
    fn insert_space_in_galaxy(
        &self,
        space: &Space,
        creator: UserId,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// Moves a space to another owning principal, if `revision` is its
    /// stored one, in one transaction: the row's owner, and the end of what
    /// was given or approved under the former one, which is the viewers'
    /// grants, the owner's approval, the space's access to its own state,
    /// and the notification, which is suspended and loses its waiting rows
    /// (GX-17, GX-18). The content
    /// sessions of the space end, so that everyone's access is decided
    /// again. The space's `wanted` number rises, and the events are written:
    /// `events.suspended` for a space with a notification. When it refuses,
    /// nothing is written.
    ///
    /// Always: [`StoreError::NotFound`] for a space, a galaxy or an account
    /// that does not exist, [`StoreError::Conflict`] when the space changed
    /// since it was read, [`StoreError::SpaceElsewhere`] for an owner this
    /// release does not know, [`StoreError::InProgress`] while a deployment,
    /// a change or a move of the backend of the space is under way, read
    /// under the space's lock (a change that nothing has written for
    /// [`crate::model::CHANGE_RUNS_AT_MOST_MS`] counts as left behind), and
    /// [`StoreError::ExternalNameTaken`] when the new principal has a space
    /// with the same external name. A principal that does not exist is told
    /// before a change of the space.
    ///
    /// Into a galaxy: [`StoreError::Invalid`] for a space that a galaxy
    /// owns already, [`StoreError::OwnerAttachments`], and
    /// [`StoreError::AtLimit`] at the galaxy's `max_spaces`. The former
    /// owner has a bound `collaborator` rule afterwards, in place of any
    /// other it had.
    ///
    /// To an account: [`StoreError::NotFound`] without an offer of the
    /// space to it, whoever else has one, and [`StoreError::Expired`] when
    /// the offer is past its time. The offer, the space's mounts and its
    /// bound rules are gone afterwards; the volumes stay.
    fn move_space(
        &self,
        space: SpaceId,
        revision: i64,
        to: MoveTo,
        now: Millis,
        events: &MoveEvents,
    ) -> impl Future<Output = StoreResult<MovedSpace>> + Send;
    /// Stores the offer of a galaxy's space to an account. A space has one:
    /// one that is past its time at `offer.created_at` is replaced, and a
    /// live one is [`StoreError::Conflict`], as is a space that no galaxy
    /// owns. The same offer again succeeds. [`StoreError::NotFound`] when
    /// the space or the account does not exist.
    fn put_offer(&self, offer: &SpaceOffer) -> impl Future<Output = StoreResult<()>> + Send;
    /// Withdraws or declines the offer of a space, and answers the one that
    /// was there. With `read`, only that one: another that took its place
    /// stays, and the answer is `None`.
    fn delete_offer(
        &self,
        space: SpaceId,
        read: Option<&SpaceOffer>,
    ) -> impl Future<Output = StoreResult<Option<SpaceOffer>>> + Send;
    /// The offer of a space, one past its time too.
    fn offer(&self, space: SpaceId)
    -> impl Future<Output = StoreResult<Option<SpaceOffer>>> + Send;
    /// The offers to an account that are live at `now`, the oldest first.
    fn offers_to(
        &self,
        user: UserId,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Vec<SpaceOffer>>> + Send;
    /// The offers of the spaces of a galaxy that are live at `now`, the
    /// oldest first.
    fn offers_in(
        &self,
        galaxy: GalaxyId,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Vec<SpaceOffer>>> + Send;
}

/// The volumes of galaxies, and the spaces that mount them (§5 of the design
/// of galaxies).
///
/// A volume counts in its galaxy, with its quota and its name, for as long as
/// it has a row, whatever its state. A state that a newer release wrote reads
/// as unknown, and every change of such a volume is
/// [`StoreError::Conflict`].
///
/// Where a method says that something changed since it was read, or that a
/// step does not go with the state, the answer is [`StoreError::Conflict`];
/// for a volume or a space that does not exist it is
/// [`StoreError::NotFound`].
pub trait VolumeRepo: Send + Sync {
    /// Stores a volume in state `creating`; [`StoreError::Invalid`] for a
    /// row that is not that of a new volume. `room` is the size of the file
    /// system of all volumes, when it is known.
    ///
    /// [`StoreError::NotFound`] without the galaxy, [`StoreError::AtLimit`]
    /// at its `max_volumes`, or the 100 of GX-68, and above its
    /// `volume_quota`, [`StoreError::NoRoom`] when the quotas of all volumes
    /// and this one are more than `room`, and [`StoreError::NameTaken`] for
    /// the name of another of the galaxy's. Decided under the galaxy's lock
    /// and one for all volumes.
    fn insert_volume(
        &self,
        volume: &Volume,
        room: Option<u64>,
    ) -> impl Future<Output = StoreResult<()>> + Send;
    /// For a volume of the kind `podman` that is `creating`: stores and
    /// answers the lowest id of `first` to `last` that no volume of the same
    /// backend has; `None` when all are taken. A volume that has a group
    /// keeps it, and it is the answer, whatever the range.
    /// [`StoreError::Invalid`] for another kind.
    fn allocate_volume_group(
        &self,
        id: VolumeId,
        first: u32,
        last: u32,
    ) -> impl Future<Output = StoreResult<Option<u32>>> + Send;
    fn volume(&self, id: VolumeId) -> impl Future<Output = StoreResult<Option<Volume>>> + Send;
    fn volume_by_name(
        &self,
        galaxy: GalaxyId,
        name: &str,
    ) -> impl Future<Output = StoreResult<Option<Volume>>> + Send;
    /// The volumes of a galaxy, by name.
    fn volumes_of(&self, galaxy: GalaxyId)
    -> impl Future<Output = StoreResult<Vec<Volume>>> + Send;
    /// The volumes of every galaxy in one of these states, the oldest first.
    /// [`VolumeState::Unknown`] finds none.
    fn volumes_in(
        &self,
        states: &[VolumeState],
    ) -> impl Future<Output = StoreResult<Vec<Volume>>> + Send;
    /// Takes one step from the state read, and answers the row as stored, or
    /// as it was when the step removes it. [`StoreError::Conflict`] when the
    /// volume is in another state, and for a step that the figure of §5 does
    /// not have; a volume that is `deleting` is removed only once `now` has
    /// reached its `delete_after`.
    ///
    /// `Made` answers [`StoreError::Conflict`] only for a volume that is no
    /// longer `creating`. While it is, and stays so, the answer is
    /// [`StoreError::Invalid`] without the group that `systemd` and `podman`
    /// need (for `podman` the one allocated counts), without the project of
    /// a hard `systemd` volume, and with another group than the one
    /// allocated. It is [`StoreError::VolumeIdTaken`] with the group of
    /// another volume of the kind (for `podman`, of the backend), or the
    /// project of any other volume. After either the caller abandons the
    /// volume.
    ///
    /// A measurement that leaves the state as it was leaves the revision.
    fn step_volume(
        &self,
        id: VolumeId,
        from: VolumeState,
        step: VolumeStep,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Volume>> + Send;
    /// Gives a volume that is `ready` or `over_quota` another quota, a lower
    /// one only while it is `ready`. A higher one is refused as in
    /// [`VolumeRepo::insert_volume`], counted with the difference; a lower
    /// one never is.
    fn resize_volume(
        &self,
        id: VolumeId,
        revision: i64,
        quota: u64,
        room: Option<u64>,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Volume>> + Send;
    /// Lets several spaces mount a volume to write, or one alone:
    /// [`StoreError::Conflict`] to turn it off while two do, or one does and
    /// another one has a row of [`VolumeRepo::former_users`] that says it
    /// wrote.
    fn set_shared_writers(
        &self,
        id: VolumeId,
        revision: i64,
        on: bool,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Volume>> + Send;
    /// Makes a volume `deleting` until `delete_after`; its data stays until
    /// then. [`StoreError::InUse`] while a space mounts it.
    fn delete_volume(
        &self,
        id: VolumeId,
        revision: i64,
        delete_after: Millis,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Volume>> + Send;
    /// Makes a volume that is `deleting` `ready` again, before its
    /// `delete_after`.
    fn restore_volume(
        &self,
        id: VolumeId,
        revision: i64,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Volume>> + Send;
    /// Mounts a volume in a space, or changes the path and the mode of the
    /// mount it has, and answers the space with its next revision; its
    /// `wanted` number rises. `mount.updated_at` is the moment of the write.
    /// The mount it has already writes nothing. Whether the path is one a
    /// volume may have is the caller's to ask.
    ///
    /// [`StoreError::InProgress`] while a deployment, a change or a move of
    /// the backend of the space is under way, as in
    /// [`GalaxyRepo::move_space`]: a change that is to carry the mount out
    /// is stored after it.
    /// [`StoreError::Conflict`] when the space changed since it was read,
    /// when the volume is not `ready`, and for one that begins to write
    /// while it is `over_quota`; [`StoreError::Invalid`] when the space is
    /// not of the volume's galaxy, or not on its backend;
    /// [`StoreError::WriterTaken`] when another space writes, or has a row of
    /// [`VolumeRepo::former_users`] that says it wrote, and the writers
    /// are not shared; [`StoreError::TooMany`] for a ninth mount of the
    /// space; [`StoreError::NameTaken`] for the path of another.
    fn put_mount(
        &self,
        mount: &VolumeMountRow,
        space_revision: i64,
    ) -> impl Future<Output = StoreResult<Space>> + Send;
    /// Ends a mount, whatever the state of the volume, and answers the space
    /// as [`VolumeRepo::put_mount`] does. [`StoreError::NotFound`] when the
    /// space does not mount the volume.
    fn delete_mount(
        &self,
        volume: VolumeId,
        space: SpaceId,
        space_revision: i64,
        now: Millis,
    ) -> impl Future<Output = StoreResult<Space>> + Send;
    /// The mounts of a space with their volumes, by path.
    fn mounts_of_space(
        &self,
        space: SpaceId,
    ) -> impl Future<Output = StoreResult<Vec<(VolumeMountRow, Volume)>>> + Send;
    /// The mounts of a volume, by space.
    fn mounts_of_volume(
        &self,
        volume: VolumeId,
    ) -> impl Future<Output = StoreResult<Vec<VolumeMountRow>>> + Send;
    /// The spaces whose units may still have the volume, or any volume, by a
    /// mount that ended or that only reads now, the oldest end first. Each
    /// write that ends a mount or makes it read-only stores its row with it:
    /// [`VolumeRepo::put_mount`], [`VolumeRepo::delete_mount`],
    /// [`GalaxyRepo::move_space`], and every deletion of a space, which also
    /// gives the rows that the space had its own time and reason.
    ///
    /// Another path of a mount stores none: the space still has the volume,
    /// and the row of the end of that mount takes in its earlier units.
    fn former_users(
        &self,
        volume: Option<VolumeId>,
    ) -> impl Future<Output = StoreResult<Vec<FormerUser>>> + Send;
    /// Deletes a row of [`VolumeRepo::former_users`], once none of the units
    /// it stands for is left. False, and nothing is deleted, when the row is
    /// not the one that was read: another mount of the space ended since.
    fn forget_former_user(
        &self,
        user: &FormerUser,
    ) -> impl Future<Output = StoreResult<bool>> + Send;
}

/// Everything a database implementation provides.
pub trait Store:
    UserRepo
    + GroupRepo
    + RoleRepo
    + ProviderRepo
    + TokenRepo
    + SessionRepo
    + DashboardRepo
    + ReviewRepo
    + SpaceRepo
    + ForeignBundleRepo
    + GeneratedRepo
    + CargoCacheRepo
    + AddressRepo
    + AccessRepo
    + DeploymentRepo
    + RunRepo
    + EnvironmentRepo
    + LeaseRepo
    + MemberRepo
    + EventRepo
    + IntegrationRepo
    + ScheduleRepo
    + MailRepo
    + HookRepo
    + NotifyRepo
    + SamlRepo
    + HostAccountRepo
    + VariantRepo
    + BackendRepo
    + RebuildRepo
    + ImageRepo
    + RemainsRepo
    + PlacementRepo
    + RemoteRepo
    + GalaxyRepo
    + VolumeRepo
{
}

impl<T> Store for T where
    T: UserRepo
        + GroupRepo
        + RoleRepo
        + ProviderRepo
        + TokenRepo
        + SessionRepo
        + DashboardRepo
        + ReviewRepo
        + SpaceRepo
        + ForeignBundleRepo
        + GeneratedRepo
        + CargoCacheRepo
        + AddressRepo
        + AccessRepo
        + DeploymentRepo
        + RunRepo
        + EnvironmentRepo
        + LeaseRepo
        + MemberRepo
        + EventRepo
        + IntegrationRepo
        + ScheduleRepo
        + MailRepo
        + HookRepo
        + NotifyRepo
        + SamlRepo
        + HostAccountRepo
        + VariantRepo
        + BackendRepo
        + RebuildRepo
        + ImageRepo
        + RemainsRepo
        + PlacementRepo
        + RemoteRepo
        + GalaxyRepo
        + VolumeRepo
{
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_that_cannot_be_used_or_is_held_has_its_own_code() {
        let e = Error::from(StoreError::Unsupported(
            "the server is version 14".to_owned(),
        ));
        assert_eq!(e.code, ErrorCode::StorageDatabaseUnsupported);
        let e = Error::from(StoreError::HeldElsewhere("the hub lease".to_owned()));
        assert_eq!(e.code, ErrorCode::StorageDatabaseInUse);
    }

    #[test]
    fn a_write_on_a_space_of_an_unknown_owner_is_elsewhere_and_no_bad_request() {
        let e = Error::from(StoreError::SpaceElsewhere);
        assert_eq!(e.code, ErrorCode::NodeSpaceElsewhere);
        assert_eq!(e.code.http_status(), Some(503));
    }

    #[test]
    fn the_refusals_of_a_galaxy_have_the_codes_of_the_design() {
        let e = Error::from(StoreError::LastOwner);
        assert_eq!(e.code.as_str(), "galaxy.last_owner");
        let e = Error::from(StoreError::AddressTaken);
        assert_eq!(e.code.as_str(), "conflict.address_taken");
        let e = Error::from(StoreError::AtLimit {
            bound: "max_spaces",
            max: 100,
        });
        assert_eq!(e.code.as_str(), "galaxy.at_limit");
        assert!(e.message.contains("`max_spaces`, which is 100"), "{e}");
        let e = Error::from(StoreError::OwnerAttachments(vec![
            "github".to_owned(),
            "gitlab".to_owned(),
        ]));
        assert_eq!(e.code.as_str(), "galaxy.owner_attachment");
        assert!(e.message.contains("github, gitlab"), "{e}");
        let e = Error::from(StoreError::Expired);
        assert_eq!(e.code.as_str(), "offer.expired");
        let e = Error::from(StoreError::NoRoom);
        assert_eq!(e.code.as_str(), "volume.no_room");
        let e = Error::from(StoreError::WriterTaken);
        assert_eq!(e.code.as_str(), "volume.writer_taken");
        let e = Error::from(StoreError::VolumeIdTaken);
        assert_eq!(e.code.as_str(), "volume.unsupported");
    }

    #[test]
    fn an_invalid_value_is_the_caller_s_bad_request() {
        let e = Error::from(StoreError::Invalid("a text holds the character U+0000"));
        assert_eq!(e.code, ErrorCode::RequestInvalid);
        assert_eq!(e.code.http_status(), Some(400));
        assert_eq!(
            e.message,
            "the value cannot be stored: a text holds the character U+0000"
        );
    }

    #[test]
    fn a_value_that_cannot_be_read_is_told_from_a_database_that_is_away() {
        assert!(StoreError::Unavailable(format!("{CORRUPT} `state`")).is_corrupt());
        assert!(!StoreError::Unavailable("connection refused".to_owned()).is_corrupt());
        assert!(!StoreError::Conflict.is_corrupt());
    }

    /// C59(8): the refusal of the credentials and a TLS failure are not
    /// asked again; a connection ended or a lock not granted in time is.
    #[test]
    fn a_refusal_of_the_credentials_is_lasting_and_a_lost_connection_is_not() {
        let unavailable = |why: &str| StoreError::Unavailable(why.to_owned());
        assert!(unavailable(&format!("{SIGN_IN_REFUSED} (SQLSTATE 28P01)")).is_lasting());
        assert!(unavailable(&format!("{TLS_FAILED}: bad certificate")).is_lasting());
        assert!(unavailable(&format!("{CORRUPT} `state`")).is_lasting());
        assert!(!unavailable("the connection was ended (SQLSTATE 57P01)").is_lasting());
        assert!(
            !unavailable("a lock was not granted within the lock timeout (SQLSTATE 55P03)")
                .is_lasting()
        );
    }

    #[test]
    fn a_store_s_refusal_text_does_not_reach_a_caller() {
        let e = Error::from(StoreError::Unsupported(
            "the role's search_path is `secret_schema, public`".to_owned(),
        ));
        assert_eq!(e.code, ErrorCode::StorageDatabaseUnsupported);
        assert_eq!(e.message, UNUSABLE_MESSAGE);
        let e = Error::from(StoreError::HeldElsewhere("hub pid 1 on host-a".to_owned()));
        assert_eq!(e.code, ErrorCode::StorageDatabaseInUse);
        assert_eq!(e.message, IN_USE_MESSAGE);
    }

    #[test]
    fn the_operator_reads_only_the_store_s_own_words() {
        let cause = |why: &str| {
            let e = Error::from(StoreError::Unavailable(why.to_owned()));
            assert_eq!(e.message, UNAVAILABLE_MESSAGE);
            e.for_operator()
        };
        // The kind of failure and the SQLSTATE; the names after it go.
        let said = cause("the database refused a statement (SQLSTATE P0001) (key runs_pkey)");
        assert!(
            said.ends_with("(the database refused a statement (SQLSTATE P0001))"),
            "{said}"
        );
        assert!(!said.contains("runs_pkey"), "{said}");
        // The driver's and the server's text stay in the log.
        let said = cause("TLS with the database failed: certificate for db.example has expired");
        assert!(said.ends_with("(TLS with the database failed)"), "{said}");
        let said = cause("the connection failed: Connection refused (os error 111)");
        assert!(said.ends_with("(the connection failed)"), "{said}");
        // SQLite's code, without SQLite's text or the trigger's message.
        let said = cause("SQLite refused a statement (SQLite code 1811): the test refuses it");
        assert!(
            said.ends_with("(SQLite refused a statement (SQLite code 1811))"),
            "{said}"
        );
        assert!(!said.contains("the test refuses"), "{said}");
        // No stored value, no path, no holder.
        let said = cause(&format!("{CORRUPT} `settings`: `{{\"secret\": 1}}`"));
        assert!(
            said.ends_with("(the database holds an invalid value)"),
            "{said}"
        );
        let said = cause("there is no database at /srv/hub/hub.db");
        assert!(said.ends_with("(there is no database)"), "{said}");
        let e = Error::from(StoreError::HeldElsewhere(
            "the `hub` lease is held by `hub pid 1 on host-a` for 20 s more".to_owned(),
        ));
        assert!(!e.for_operator().contains("host-a"), "{}", e.for_operator());
        // A text with no phrase of its own is not passed on either.
        let said = cause("x: y");
        assert!(
            said.ends_with("(a failure the store does not name)"),
            "{said}"
        );
        // The code is read from the store's words, not from what follows.
        let said = cause("the connection failed: SQLSTATE 12345 in a message");
        assert!(said.ends_with("(the connection failed)"), "{said}");
    }
}
