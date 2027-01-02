//! The store a Hub uses: SQLite or Postgres, chosen by the configuration
//! (stage 5, piece 5.1-C2).
//!
//! [`HubStore`] forwards every method of every repository to the store it
//! holds. The methods are listed once, in [`forward!`]'s call below: a
//! method added to a trait and not listed there does not compile.

use crate::hold::LeaseTiming;
use crate::model::GeneratedValue;
use crate::model::{
    AccessRule, Address, AddressAdded, Approved, Attachment, AttemptPolicy, AuthCode, Bundle,
    Change, ChangeState, Connection, ContentSession, Deployment, DeploymentSource, DeploymentState,
    DeviceCode, DeviceCodeId, DevicePoll, DeviceStart, DeviceStartLimit, EndWrites, EndedRun,
    Environment, EnvironmentState, Firing, ForeignBundle, Grant, Group, Identity, IdentityId,
    Integration, Lease, LoginAttempt, LoginReservation, LoginReservations, MailCount, Millis,
    OutboxRow, Output, Owner, Principal, ProviderRecord, Run, SamlCaps, SamlFinish, SamlRequest,
    ScheduleRow, SealedTokens, Secret, SecretChange, Session, Source, Space, SpaceHub, SpaceMail,
    StrayUnit, Token, User, Version,
};
use crate::model::{
    Activated, GoneVariant, ImageRow, ImageUseCount, PurgedVariant, Remain, StoredUid,
};
use crate::model::{Admitted, Ended, RunGate, TakeGate, Taken};
use crate::model::{
    AtStart, BackendRow, BackendsAtStart, KindClash, ProtectionCheck, RebuildRow, RebuildSpaceRow,
};
use crate::model::{
    Beat, Beaten, GoneReport, JoinRefused, JoinRule, Joined, LeaseHeld, Leased, LeftRunning,
    Member, MemberActivated, NewMember, NodeId,
};
use crate::model::{
    BelowMinimum, Claimed, Dropped, Entry, PlaceClaim, PlacementRow, Restamped, RunningPlaces,
    Unseen,
};
use crate::model::{
    CacheClaim, ClaimEnd, DashboardBinding, DashboardCode, DashboardIssue, EnvironmentClaim,
    EnvironmentClaimed, OldTree, Review,
};
use crate::model::{
    DeletedCredentials, DeploymentEnd, DueNotify, HookCounted, HookMade, HookRotation, NotifyCaps,
    NotifyEnqueued, NotifyFacts, NotifyRow, NotifySealed, NotifyTold, NotifyWait, PollMarked,
    SpaceHook, SpaceNotify,
};
use crate::model::{DeletedRole, EndedDeployment, ServedTree, ServesUploaded};
use crate::model::{FormerUser, Volume, VolumeMountRow, VolumeStep};
use crate::model::{Galaxy, GalaxyMember, MoveEvents, MoveTo, MovedSpace, SpaceOffer};
use crate::model::{GroupWrite, GroupWritten, RoleRow, RoleUse, Written};
use crate::model::{Inserted, MemberPod, RemoteChange, RemoteInstance, RemoteSweep, Room};
#[cfg(feature = "postgres")]
use crate::postgres::{HubLease, MembersRule, PgMemberHold, PgStore};
use crate::repo::*;
use crate::sqlite::{SafeguardFacts, SqliteStore};
use openseat_types::ErrorCode;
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
use std::collections::BTreeMap;
use std::future::Future;
use std::net::IpAddr;
use std::time::Duration;

/// The database of a Hub.
#[derive(Clone)]
pub enum HubStore {
    Sqlite(SqliteStore),
    #[cfg(feature = "postgres")]
    Postgres(PgStore),
    /// A handle that follows the handle of the member this process is
    /// now (C96): see [`HubStore::following`].
    Following(Following),
}

/// A store that is one database, never a handle that follows another.
#[derive(Clone)]
enum Plain {
    Sqlite(SqliteStore),
    #[cfg(feature = "postgres")]
    Postgres(PgStore),
}

impl Plain {
    fn into_store(self) -> HubStore {
        match self {
            Plain::Sqlite(store) => HubStore::Sqlite(store),
            #[cfg(feature = "postgres")]
            Plain::Postgres(store) => HubStore::Postgres(store),
        }
    }
}

/// The handle of the member a process is now, shared by every part of
/// the process that is not one task's own work (C96).
///
/// A Hub that was declared gone rejoins as a new member, with a new
/// handle; the handle of the earlier member is refused for ever. What
/// serves requests and what runs for the life of the process reads
/// through a following handle, so that it writes as the member the
/// process is now. A task that drives one piece of work must not: it
/// runs inside [`pin_task`], and then every call it makes through a
/// following handle uses the handle that was current at its first call,
/// also after a rejoin. Its writes are refused once that member is
/// ended, and nothing of it commits under the new member.
#[derive(Clone)]
pub struct Following {
    now: std::sync::Arc<std::sync::RwLock<Plain>>,
}

/// Sets what a following handle follows: held by the membership.
#[derive(Clone)]
pub struct Follow {
    now: std::sync::Arc<std::sync::RwLock<Plain>>,
}

impl Follow {
    /// From now on the following handles use `next`, except inside a
    /// task that was pinned before.
    pub fn set(&self, next: &HubStore) {
        let next = next.plain_unscoped();
        *self.now.write().unwrap_or_else(|e| e.into_inner()) = next;
    }
}

/// What the calls of one task are scoped by.
struct Scope {
    /// The handle the task's first call through a following handle used.
    pinned: Option<std::sync::OnceLock<Plain>>,
    /// The lease the task's writes are made under.
    lease: Option<LeaseHeld>,
}

tokio::task_local! {
    static SCOPE: Scope;
}

/// Runs `work` as one task's own work (C96): every call it makes through
/// a following handle uses the handle that was current at its first such
/// call. The scope does not reach a task that `work` spawns; such a task
/// is pinned by itself.
pub async fn pin_task<F: Future>(work: F) -> F::Output {
    let lease = SCOPE.try_with(|scope| scope.lease.clone()).ok().flatten();
    let pinned = SCOPE
        .try_with(|scope| scope.pinned.as_ref().and_then(|pin| pin.get().cloned()))
        .ok()
        .flatten();
    let cell = std::sync::OnceLock::new();
    if let Some(pinned) = pinned {
        let _ = cell.set(pinned);
    }
    SCOPE
        .scope(
            Scope {
                pinned: Some(cell),
                lease,
            },
            work,
        )
        .await
}

/// Runs `work` under `lease` (C5): every writing transaction it makes
/// through a [`HubStore`] also ends with a read of the lease's row,
/// before the member's own check, as through [`HubStore::under`]. On
/// SQLite nothing is checked. The scope does not reach a task that
/// `work` spawns.
pub async fn under_lease<F: Future>(lease: &LeaseHeld, work: F) -> F::Output {
    let pinned = SCOPE
        .try_with(|scope| scope.pinned.as_ref().map(|pin| pin.get().cloned()))
        .ok()
        .flatten();
    let pinned = pinned.map(|found| {
        let cell = std::sync::OnceLock::new();
        if let Some(found) = found {
            let _ = cell.set(found);
        }
        cell
    });
    SCOPE
        .scope(
            Scope {
                pinned,
                lease: Some(lease.clone()),
            },
            work,
        )
        .await
}

/// The lease of the task's scope, if it has one.
#[cfg(feature = "postgres")]
fn scoped_lease() -> Option<LeaseHeld> {
    SCOPE.try_with(|scope| scope.lease.clone()).ok().flatten()
}

/// `store`, under the lease of the task's scope if it has one.
#[cfg(feature = "postgres")]
fn leased(store: &PgStore) -> std::borrow::Cow<'_, PgStore> {
    match scoped_lease() {
        Some(lease) => std::borrow::Cow::Owned(store.under(&lease)),
        None => std::borrow::Cow::Borrowed(store),
    }
}

impl Following {
    /// The handle followed now, whatever the task's scope says.
    fn current(&self) -> Plain {
        self.now.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The handle this call uses: the task's pinned one, else the one
    /// followed now.
    fn plain(&self) -> Plain {
        SCOPE
            .try_with(|scope| {
                scope
                    .pinned
                    .as_ref()
                    .map(|pin| pin.get_or_init(|| self.current()).clone())
            })
            .ok()
            .flatten()
            .unwrap_or_else(|| self.current())
    }
}

/// Which database a [`HubStore`] uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatabaseKind {
    Sqlite,
    Postgres,
}

impl DatabaseKind {
    /// `sqlite` or `postgres`, as admin status and `check` say it.
    pub fn as_str(self) -> &'static str {
        match self {
            DatabaseKind::Sqlite => "sqlite",
            DatabaseKind::Postgres => "postgres",
        }
    }
}

/// What makes a database one Hub's at a time: on SQLite the lock on the
/// file, which the store holds while it is open; on Postgres the `hub`
/// lease (C44), which the holder renews.
pub enum HubHold {
    /// SQLite: nothing to renew.
    File,
    #[cfg(feature = "postgres")]
    Lease(Box<HubLease>),
}

impl HubHold {
    /// Renews the hold. Always succeeds on SQLite.
    pub async fn renew(&mut self) -> StoreResult<()> {
        match self {
            HubHold::File => Ok(()),
            #[cfg(feature = "postgres")]
            HubHold::Lease(lease) => lease.renew().await.map(|_| ()),
        }
    }

    /// Gives the hold up, on a clean stop.
    pub async fn release(self) -> StoreResult<()> {
        match self {
            HubHold::File => Ok(()),
            #[cfg(feature = "postgres")]
            HubHold::Lease(lease) => (*lease).release().await,
        }
    }

    /// Whether it must be renewed: a lease, not a file's lock.
    pub fn is_lease(&self) -> bool {
        !matches!(self, HubHold::File)
    }

    /// When the last take or renewal that succeeded was sent, on
    /// [`crate::lease_clock`]; `None` for a file's lock.
    pub fn renewed_at(&self) -> Option<std::time::Duration> {
        match self {
            HubHold::File => None,
            #[cfg(feature = "postgres")]
            HubHold::Lease(lease) => Some(lease.renewed_at()),
        }
    }
}

impl HubHold {
    /// The members that were stopped while runs of them went on, each
    /// with its unfinished runs, as the take found them (C111). None on
    /// SQLite, where the one Hub that opens the database joins it.
    pub fn left_running(&self) -> &[LeftRunning] {
        match self {
            HubHold::File => &[],
            #[cfg(feature = "postgres")]
            HubHold::Lease(lease) => lease.left_running(),
        }
    }
}

/// What [`HubStore::hold_member`] answers.
pub enum HeldMember {
    /// The join made a member, and this process holds it.
    Held(Box<MemberHold>),
    /// The join was refused, as [`Joined::Refused`] says.
    Refused(JoinRefused),
}

/// A member, held by the process that joined as it (C96). On Postgres
/// the hold owns one connection that is in no pool, for the heartbeat; on
/// SQLite it owns none.
pub struct MemberHold {
    member: Member,
    by: HeldBy,
    /// The deployments the join ended (C120(3)).
    ended: Vec<EndedDeployment>,
}

enum HeldBy {
    /// SQLite: the lock on the file is the member's fence.
    File {
        store: SqliteStore,
        /// [`crate::lease_clock`] of the last heartbeat, in ms.
        beat_sent_at: std::sync::atomic::AtomicU64,
    },
    #[cfg(feature = "postgres")]
    Connection(PgMemberHold),
}

fn clock_ms() -> u64 {
    u64::try_from(crate::lease_clock().as_millis()).unwrap_or(u64::MAX)
}

impl MemberHold {
    pub fn id(&self) -> &NodeId {
        &self.member.id
    }

    /// The member as the join made it.
    pub fn member(&self) -> &Member {
        &self.member
    }

    /// The deployments that the join of this member ended in the
    /// database, with the members it ended (C120(3)): the process that
    /// joined writes the end of each into the deployment's log and
    /// records its event, as the member that drove it would have.
    pub fn ended_deployments(&self) -> &[EndedDeployment] {
        &self.ended
    }

    /// The handle as this member. On Postgres its writes are fenced by
    /// the member's row on the server, and are sent only until
    /// [`crate::hold::MEMBER_WRITES_FOR`] after the last heartbeat that
    /// succeeded was sent.
    pub fn store(&self) -> HubStore {
        match &self.by {
            HeldBy::File { store, .. } => HubStore::Sqlite(store.clone()),
            #[cfg(feature = "postgres")]
            HeldBy::Connection(hold) => HubStore::Postgres(hold.store()),
        }
    }

    /// Sends a heartbeat. On Postgres, on the hold's own connection with
    /// a statement timeout of 5 s: the moment it is sent is recorded
    /// first, and when the answer is [`Beaten::Is`] the local check of
    /// the hold's handles moves to that moment and 20 s; when it is
    /// [`Beaten::Gone`] they are shut at once. On SQLite nothing is
    /// written: the answer is the member's state, and the host's time.
    pub async fn beat(&self, published: Option<&str>) -> StoreResult<Beaten> {
        match &self.by {
            HeldBy::File {
                store,
                beat_sent_at,
            } => {
                let _ = published;
                let sent = clock_ms();
                let now = store.database_now().await?;
                match store.member(&self.member.id).await? {
                    Some(member) if !member.state.is_ended() => {
                        beat_sent_at.store(sent, std::sync::atomic::Ordering::SeqCst);
                        Ok(Beaten::Is(member.state, now))
                    }
                    _ => Ok(Beaten::Gone),
                }
            }
            #[cfg(feature = "postgres")]
            HeldBy::Connection(hold) => hold.beat(published).await,
        }
    }

    /// When the last heartbeat that succeeded was sent, on
    /// [`crate::lease_clock`].
    pub fn beat_sent_at(&self) -> Duration {
        match &self.by {
            HeldBy::File { beat_sent_at, .. } => {
                Duration::from_millis(beat_sent_at.load(std::sync::atomic::Ordering::SeqCst))
            }
            #[cfg(feature = "postgres")]
            HeldBy::Connection(hold) => hold.beat_sent_at(),
        }
    }

    /// Makes the member `active`, as [`MemberRepo::activate_member`]
    /// says.
    pub async fn activate(&self) -> StoreResult<MemberActivated> {
        match &self.by {
            HeldBy::File { store, .. } => store.activate_member(&self.member.id).await,
            #[cfg(feature = "postgres")]
            HeldBy::Connection(hold) => hold.activate().await,
        }
    }

    /// Ends the member at an orderly stop, as
    /// [`MemberRepo::leave_member`] says, and gives the hold up.
    pub async fn leave(self, running: bool) -> StoreResult<bool> {
        match self.by {
            HeldBy::File { store, .. } => store.leave_member(&self.member.id, running).await,
            #[cfg(feature = "postgres")]
            HeldBy::Connection(hold) => hold.leave(running).await,
        }
    }
}

impl From<SqliteStore> for HubStore {
    fn from(store: SqliteStore) -> HubStore {
        HubStore::Sqlite(store)
    }
}

#[cfg(feature = "postgres")]
impl From<PgStore> for HubStore {
    fn from(store: PgStore) -> HubStore {
        HubStore::Postgres(store)
    }
}

impl HubStore {
    /// A handle that follows `first` until [`Follow::set`] names another
    /// (C96), and what sets it. See [`Following`].
    pub fn following(first: &HubStore) -> (HubStore, Follow) {
        let now = std::sync::Arc::new(std::sync::RwLock::new(first.plain_unscoped()));
        (
            HubStore::Following(Following {
                now: std::sync::Arc::clone(&now),
            }),
            Follow { now },
        )
    }

    /// The handle this call goes through, which follows nothing: for a
    /// following handle the one the task is pinned to, else the one
    /// followed now. A caller that keeps it keeps writing as the member
    /// of that handle.
    pub fn pinned(&self) -> HubStore {
        self.plain().into_store()
    }

    fn plain(&self) -> Plain {
        match self {
            HubStore::Sqlite(store) => Plain::Sqlite(store.clone()),
            #[cfg(feature = "postgres")]
            HubStore::Postgres(store) => Plain::Postgres(store.clone()),
            HubStore::Following(following) => following.plain(),
        }
    }

    fn plain_unscoped(&self) -> Plain {
        match self {
            HubStore::Following(following) => following.current(),
            other => other.plain(),
        }
    }

    /// The PostgreSQL handle this call goes through; `None` on SQLite.
    #[cfg(feature = "postgres")]
    pub fn postgres(&self) -> Option<PgStore> {
        match self.plain() {
            Plain::Sqlite(_) => None,
            Plain::Postgres(store) => Some(store),
        }
    }

    /// Which database this is.
    pub fn kind(&self) -> DatabaseKind {
        match self.plain() {
            Plain::Sqlite(_) => DatabaseKind::Sqlite,
            #[cfg(feature = "postgres")]
            Plain::Postgres(_) => DatabaseKind::Postgres,
        }
    }

    /// The number of the newest migration this release knows; the same on
    /// both databases (C45).
    pub fn schema_version() -> i64 {
        SqliteStore::schema_version()
    }

    /// The same store, with its calls on the connections kept for
    /// background work and readiness (C42). On SQLite the same store.
    pub fn background(&self) -> HubStore {
        match self.plain() {
            Plain::Sqlite(store) => HubStore::Sqlite(store),
            #[cfg(feature = "postgres")]
            Plain::Postgres(store) => HubStore::Postgres(store.background()),
        }
    }

    /// Whether the database answers a query now.
    pub async fn ping(&self) -> bool {
        match self.plain() {
            Plain::Sqlite(store) => store.ping().await,
            #[cfg(feature = "postgres")]
            Plain::Postgres(store) => store.ping().await,
        }
    }

    /// Whether the connections were closed: a Hub whose store is closed
    /// has stopped, whatever still holds its values.
    pub fn is_closed(&self) -> bool {
        match self.plain() {
            Plain::Sqlite(store) => store.is_closed(),
            #[cfg(feature = "postgres")]
            Plain::Postgres(store) => store.is_closed(),
        }
    }

    /// Closes the connections.
    pub async fn close(&self) {
        match self.plain() {
            Plain::Sqlite(store) => store.close().await,
            #[cfg(feature = "postgres")]
            Plain::Postgres(store) => store.close().await,
        }
    }

    /// The installation's id (C45, C48): made by the migration that
    /// brought it, and copied with the data when an installation moves.
    pub async fn installation_id(&self) -> StoreResult<String> {
        match self.plain() {
            Plain::Sqlite(store) => store.installation_id().await,
            #[cfg(feature = "postgres")]
            Plain::Postgres(store) => store.installation_id().await,
        }
    }

    /// Whether the database records that the installation's Hubs take
    /// `hub.lock` (migration 38; stage 6, C94).
    pub async fn hub_lock_recorded(&self) -> StoreResult<bool> {
        match self.plain() {
            Plain::Sqlite(store) => store.hub_lock_recorded().await,
            #[cfg(feature = "postgres")]
            Plain::Postgres(store) => store.hub_lock_recorded().await,
        }
    }

    /// Records, on PostgreSQL, that a Hub outside the cluster uses the
    /// database, so that a Hub of release 6.4-D refuses it (stage 6,
    /// 6.4-J). Nothing on SQLite, where `hub.lock` alone separates them.
    pub async fn record_outside(&self, now: Millis) -> StoreResult<()> {
        match self.plain() {
            Plain::Sqlite(_) => Ok(()),
            #[cfg(feature = "postgres")]
            Plain::Postgres(store) => store.record_outside(now).await,
        }
    }

    /// The events of a space after `after`, oldest first, from `since` on:
    /// for reading a log forward and for following it.
    pub async fn list_events_after(
        &self,
        space: SpaceId,
        after: Option<EventId>,
        since: Option<Millis>,
        limit: u32,
    ) -> StoreResult<Vec<Event>> {
        match self.plain() {
            Plain::Sqlite(store) => store.list_events_after(space, after, since, limit).await,
            #[cfg(feature = "postgres")]
            Plain::Postgres(store) => store.list_events_after(space, after, since, limit).await,
        }
    }

    /// The events of every space and the Hub's own after `after`, oldest
    /// first, from `since` on: the server-wide log.
    pub async fn list_all_events_after(
        &self,
        after: Option<EventId>,
        since: Option<Millis>,
        limit: u32,
    ) -> StoreResult<Vec<Event>> {
        match self.plain() {
            Plain::Sqlite(store) => store.list_all_events_after(after, since, limit).await,
            #[cfg(feature = "postgres")]
            Plain::Postgres(store) => store.list_all_events_after(after, since, limit).await,
        }
    }

    /// Makes the database this process's alone: on SQLite the store holds
    /// the lock on the file already; on Postgres the `hub` lease is taken
    /// for `holder` as `timing` says, by the database's clock, or
    /// [`StoreError::HeldElsewhere`] (C44, C56).
    pub async fn hold_hub(&self, holder: &str, timing: LeaseTiming) -> StoreResult<HubHold> {
        match self.plain() {
            Plain::Sqlite(_) => {
                let _ = (holder, timing);
                Ok(HubHold::File)
            }
            #[cfg(feature = "postgres")]
            Plain::Postgres(store) => store
                .hold_hub(holder, timing)
                .await
                .map(|lease| HubHold::Lease(Box::new(lease))),
        }
    }

    /// As [`HubStore::hold_hub`], for a command among the members of a
    /// cluster (C106, C111): refused with [`StoreError::HeldElsewhere`],
    /// naming the nodes, while a member is not ended and its heartbeat is
    /// younger than `node_timeout`, and, with the time left, while a
    /// member ended as `silent` has a last heartbeat younger than
    /// `members_wait`. Members with older heartbeats the take ends as
    /// `silent` itself. [`HubStore::hold_hub`] applies the same with the
    /// default node timeout and wait.
    pub async fn hold_hub_among(
        &self,
        holder: &str,
        timing: LeaseTiming,
        node_timeout: Duration,
        members_wait: Duration,
    ) -> StoreResult<HubHold> {
        match self.plain() {
            Plain::Sqlite(_) => {
                let _ = (holder, timing, node_timeout, members_wait);
                Ok(HubHold::File)
            }
            #[cfg(feature = "postgres")]
            Plain::Postgres(store) => store
                .hold_hub_among(
                    holder,
                    timing,
                    MembersRule {
                        node_timeout,
                        members_wait,
                    },
                )
                .await
                .map(|lease| HubHold::Lease(Box::new(lease))),
        }
    }

    /// Joins as `member` by `rule` and holds the member the join made
    /// (C96). On Postgres this store's own handle, and its clones, send
    /// no writing transaction but a join from then on, for the life of
    /// the process (C108): the writes go through [`MemberHold::store`].
    /// After an error, call again with the same `member`, id included: a
    /// join that had committed answers its own row.
    pub async fn hold_member(
        &self,
        member: &NewMember,
        rule: &JoinRule,
    ) -> StoreResult<HeldMember> {
        match self.plain() {
            Plain::Sqlite(store) => Ok(match store.join_member_ending(member, rule).await? {
                (Joined::Member(member), ended) => HeldMember::Held(Box::new(MemberHold {
                    member: *member,
                    by: HeldBy::File {
                        store: store.clone(),
                        beat_sent_at: std::sync::atomic::AtomicU64::new(clock_ms()),
                    },
                    ended,
                })),
                (Joined::Refused(why), _) => HeldMember::Refused(why),
            }),
            #[cfg(feature = "postgres")]
            Plain::Postgres(store) => Ok(match store.hold_member(member, rule).await? {
                Ok((member, hold)) => HeldMember::Held(Box::new(MemberHold {
                    member,
                    ended: hold.ended_deployments().to_vec(),
                    by: HeldBy::Connection(hold),
                })),
                Err(why) => HeldMember::Refused(why),
            }),
        }
    }

    /// A handle "as" the member `id`, with the server's check only: for
    /// tests and the conformance cases. Each of its writing transactions
    /// ends with the member's check, and is refused for ever once that
    /// member is ended (C96). On SQLite the same store.
    pub fn as_member(&self, id: &NodeId) -> HubStore {
        match self.plain() {
            Plain::Sqlite(store) => HubStore::Sqlite(store.as_member(id)),
            #[cfg(feature = "postgres")]
            Plain::Postgres(store) => HubStore::Postgres(store.as_member(id)),
        }
    }

    /// The same handle, whose writing transactions also end with a read
    /// of the row of `lease`, before the member's own check (C5). On
    /// SQLite the same store.
    pub fn under(&self, lease: &LeaseHeld) -> HubStore {
        match self.plain() {
            Plain::Sqlite(store) => HubStore::Sqlite(store.under(lease)),
            #[cfg(feature = "postgres")]
            Plain::Postgres(store) => HubStore::Postgres(store.under(lease)),
        }
    }

    /// What the safeguards of stage 4 count (C50): integrations, users'
    /// connections, secrets, the spaces that hold secrets with their
    /// backend, and what each backend last established. Read through the
    /// repositories, so the same on both databases.
    pub async fn safeguard_facts(&self) -> StoreResult<SafeguardFacts> {
        let secrets = self.list_all_secrets().await?;
        let mut secret_spaces: Vec<(String, Option<String>)> = self
            .list_spaces()
            .await?
            .into_iter()
            .filter(|space| secrets.iter().any(|secret| secret.space_id == space.id))
            .map(|space| (space.name.as_str().to_owned(), space.backend.clone()))
            .collect();
        secret_spaces.sort();
        let mut checks = Vec::new();
        for backend in self.backends().await? {
            if let Some(check) = self.protections(&backend.name).await? {
                checks.push(check);
            }
        }
        checks.sort_by(|a, b| a.backend.cmp(&b.backend));
        let count = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
        Ok(SafeguardFacts {
            integrations: count(self.list_integrations().await?.len()),
            connections: count(self.list_connections().await?.len()),
            secrets: count(secrets.len()),
            secret_spaces,
            checks,
        })
    }
}

/// One forwarding method per trait method: the store held answers.
macro_rules! forward {
    ($( $repo:ident {
        $( fn $name:ident($($arg:ident: $ty:ty),* $(,)?) -> $out:ty; )*
    } )*) => {
        $( impl $repo for HubStore {
            $( fn $name(&self $(, $arg: $ty)*) -> impl Future<Output = $out> + Send {
                async move {
                    match self {
                        HubStore::Sqlite(store) => <SqliteStore as $repo>::$name(store $(, $arg)*).await,
                        #[cfg(feature = "postgres")]
                        HubStore::Postgres(store) => <PgStore as $repo>::$name(&leased(store) $(, $arg)*).await,
                        HubStore::Following(following) => match following.plain() {
                            Plain::Sqlite(store) => <SqliteStore as $repo>::$name(&store $(, $arg)*).await,
                            #[cfg(feature = "postgres")]
                            Plain::Postgres(store) => <PgStore as $repo>::$name(&leased(&store) $(, $arg)*).await,
                        },
                    }
                }
            } )*
        } )*
        $( #[cfg(feature = "testing")]
        impl $repo for crate::testing_faults::Faulty {
            $( fn $name(&self $(, $arg: $ty)*) -> impl Future<Output = $out> + Send {
                async move {
                    let named = crate::testing_faults::fault_name(stringify!($name));
                    let lose = self.gate(named).await;
                    let answer = <HubStore as $repo>::$name(&self.inner $(, $arg)*).await;
                    self.after(named, answer, lose)
                }
            } )*
        } )*
    };
}

forward! {
    UserRepo {
        fn insert_user(user: &User) -> StoreResult<()>;
        fn user(id: UserId) -> StoreResult<Option<User>>;
        fn user_by_name(name: &str) -> StoreResult<Option<User>>;
        fn user_number(id: UserId) -> StoreResult<Option<i64>>;
        fn list_users() -> StoreResult<Vec<User>>;
        fn list_users_numbered() -> StoreResult<Vec<(User, Option<i64>)>>;
        fn update_user(user: &User) -> StoreResult<User>;
        fn update_user_keeping_an_admin(user: &User) -> StoreResult<User>;
        fn delete_user(id: UserId, revision: i64) -> StoreResult<Vec<(GalaxyId, GalaxyName)>>;
        fn delete_user_keeping_an_admin(id: UserId, revision: i64) -> StoreResult<Vec<(GalaxyId, GalaxyName)>>;
    }
    GroupRepo {
        fn insert_group(group: &Group) -> StoreResult<()>;
        fn group(id: GroupId) -> StoreResult<Option<Group>>;
        fn group_by_name(name: &str) -> StoreResult<Option<Group>>;
        fn list_groups() -> StoreResult<Vec<Group>>;
        fn update_group(group: &Group) -> StoreResult<Group>;
        fn delete_group(id: GroupId, revision: i64) -> StoreResult<Vec<(GalaxyId, GalaxyName)>>;
        fn add_group_member(group: GroupId, user: UserId, now: Millis) -> StoreResult<()>;
        fn remove_group_member(group: GroupId, user: UserId) -> StoreResult<()>;
        fn set_group_members(group: GroupId, users: &[UserId], now: Millis) -> StoreResult<()>;
        fn list_group_members(group: GroupId) -> StoreResult<Vec<User>>;
        fn list_groups_of_user(user: UserId) -> StoreResult<Vec<Group>>;
        fn set_groups_of_user_from(user: UserId, source: &str, identity: IdentityId, groups: &[GroupId], now: Millis) -> StoreResult<()>;
        fn insert_identity(identity: &Identity) -> StoreResult<()>;
        fn identity_by_subject(provider: &str, subject: &str) -> StoreResult<Option<Identity>>;
        fn list_identities(user: UserId) -> StoreResult<Vec<Identity>>;
        fn delete_identity(id: IdentityId) -> StoreResult<Vec<String>>;
    }
    ProviderRepo {
        fn provider_record(provider_id: &str) -> StoreResult<Option<ProviderRecord>>;
        fn record_provider(provider_id: &str, issuer: &str, now: Millis) -> StoreResult<ProviderRecord>;
        fn list_provider_records() -> StoreResult<Vec<ProviderRecord>>;
        fn insert_device_code(code: &DeviceCode) -> StoreResult<()>;
        fn device_code(id: DeviceCodeId) -> StoreResult<Option<DeviceCode>>;
        fn device_code_by_user_code(user_code_hash: &str) -> StoreResult<Option<DeviceCode>>;
        fn start_device_code(code: &DeviceCode, now: Millis, limit: DeviceStartLimit) -> StoreResult<DeviceStart>;
        fn decide_device_code(id: DeviceCodeId, user: UserId, approved_scopes: Option<&[String]>, signed_in_at: Option<Millis>, now: Millis) -> StoreResult<Option<DeviceCode>>;
        fn poll_device_code(device_code_hash: &str, now: Millis, min_interval: Millis) -> StoreResult<DevicePoll>;
        fn delete_approved_device_codes_of_user(user: UserId) -> StoreResult<u64>;
        fn delete_expired_device_codes(now: Millis) -> StoreResult<u64>;
    }
    TokenRepo {
        fn insert_token(token: &Token) -> StoreResult<()>;
        fn token(id: TokenId) -> StoreResult<Option<Token>>;
        fn token_by_hash(hash: &str) -> StoreResult<Option<Token>>;
        fn list_tokens(user: Option<UserId>) -> StoreResult<Vec<Token>>;
        fn touch_token(id: TokenId, now: Millis) -> StoreResult<()>;
        fn delete_token(id: TokenId) -> StoreResult<()>;
        fn delete_credentials_of_user(user: UserId) -> StoreResult<DeletedCredentials>;
        fn connect_key_known(hash: &str) -> StoreResult<bool>;
        fn delete_expired_tokens(now: Millis) -> StoreResult<u64>;
        fn login_attempt(user_name: &str, client_addr: IpAddr) -> StoreResult<Option<LoginAttempt>>;
        fn put_login_attempt(attempt: &LoginAttempt) -> StoreResult<LoginAttempt>;
        fn reserve_login_attempt(user_name: &str, client_addr: IpAddr, now: Millis, policy: AttemptPolicy) -> StoreResult<LoginReservation>;
        fn delete_login_attempt(user_name: &str, client_addr: IpAddr) -> StoreResult<()>;
        fn delete_passed_login_attempts(now: Millis) -> StoreResult<u64>;
    }
    SessionRepo {
        fn insert_session(session: &Session) -> StoreResult<()>;
        fn session(id: SessionId) -> StoreResult<Option<Session>>;
        fn sessions_of_user(user: UserId) -> StoreResult<Vec<Session>>;
        fn session_by_hash(value_hash: &str) -> StoreResult<Option<Session>>;
        fn touch_session(id: SessionId, last_seen_at: Millis, expires_at: Millis) -> StoreResult<()>;
        fn prove_session(id: SessionId, user: UserId, at: Millis) -> StoreResult<bool>;
        fn delete_session(id: SessionId) -> StoreResult<()>;
        fn delete_sessions_of_user(user: UserId, keep: Option<SessionId>) -> StoreResult<u64>;
        fn delete_expired_sessions(now: Millis) -> StoreResult<u64>;
        fn insert_content_session(session: &ContentSession) -> StoreResult<()>;
        fn content_session_by_hash(value_hash: &str) -> StoreResult<Option<ContentSession>>;
        fn content_session(id: crate::model::ContentSessionId) -> StoreResult<Option<ContentSession>>;
        fn delete_content_sessions_of_space(space: SpaceId) -> StoreResult<u64>;
        fn delete_expired_content_sessions(now: Millis) -> StoreResult<u64>;
        fn insert_auth_code(code: &AuthCode) -> StoreResult<()>;
        fn auth_code_by_hash(code_hash: &str) -> StoreResult<Option<AuthCode>>;
        fn use_auth_code(code_hash: &str, now: Millis) -> StoreResult<Option<AuthCode>>;
        fn delete_expired_auth_codes(now: Millis) -> StoreResult<u64>;
    }
    ForeignBundleRepo {
        fn put_foreign_bundle(bundle: &ForeignBundle, keep: &[ForeignBundleId], max: usize) -> StoreResult<Vec<ForeignBundle>>;
        fn foreign_bundle(id: ForeignBundleId) -> StoreResult<Option<ForeignBundle>>;
        fn held_foreign_bundles(space: SpaceId) -> StoreResult<Vec<ForeignBundle>>;
        fn list_foreign_bundles() -> StoreResult<Vec<ForeignBundle>>;
        fn delete_foreign_bundle(id: ForeignBundleId) -> StoreResult<bool>;
    }
    GeneratedRepo {
        fn generated_values(space: SpaceId) -> StoreResult<Vec<GeneratedValue>>;
        fn insert_generated_value_if_absent(value: &GeneratedValue) -> StoreResult<bool>;
        fn list_all_generated_values() -> StoreResult<Vec<GeneratedValue>>;
        fn reseal_generated_value(space: SpaceId, name: &str, old_key_id: &str, key_id: &str, ciphertext: &[u8]) -> StoreResult<bool>;
    }
    CargoCacheRepo {
        fn cargo_cache_generation(space: SpaceId) -> StoreResult<u64>;
        fn next_cargo_cache_generation(space: SpaceId) -> StoreResult<u64>;
    }
    SpaceRepo {
        fn insert_space(space: &Space) -> StoreResult<()>;
        fn space(id: SpaceId) -> StoreResult<Option<Space>>;
        fn space_by_name(name: &str) -> StoreResult<Option<Space>>;
        fn list_spaces() -> StoreResult<Vec<Space>>;
        fn galaxy_name(id: GalaxyId) -> StoreResult<Option<String>>;
        fn update_space(space: &Space) -> StoreResult<Space>;
        fn delete_space(id: SpaceId, revision: i64) -> StoreResult<()>;
        fn delete_space_cascade(id: SpaceId, revision: i64) -> StoreResult<()>;
        fn container_uid(space: SpaceId) -> StoreResult<Option<u32>>;
        fn allocate_container_uid(space: SpaceId, first: u32, last: u32) -> StoreResult<Option<u32>>;
        fn container_uids() -> StoreResult<Vec<StoredUid>>;
    }
    AddressRepo {
        fn addresses_of_space(space: SpaceId) -> StoreResult<Vec<Address>>;
        fn address(id: AddressId) -> StoreResult<Option<Address>>;
        fn address_by_value(value: &str) -> StoreResult<Option<Address>>;
        fn insert_address(alias: &Address, limit: u32) -> StoreResult<AddressAdded>;
        fn delete_address(space: SpaceId, value: &str, now: Millis) -> StoreResult<Option<Address>>;
        fn set_primary_address(space: SpaceId, value: &str, now: Millis) -> StoreResult<Option<Address>>;
    }
    AccessRepo {
        fn write_access(space: &Space, rules: &[AccessRule], end_bound: &[Principal]) -> StoreResult<Space>;
        fn list_access_rules(space: SpaceId) -> StoreResult<Vec<AccessRule>>;
        fn list_access_rules_of_user(user: UserId) -> StoreResult<Vec<AccessRule>>;
        fn put_access_rule(rule: &AccessRule) -> StoreResult<()>;
        fn delete_access_rule(space: SpaceId, principal: Principal) -> StoreResult<()>;
        fn replace_access_rules(space: SpaceId, rules: &[AccessRule]) -> StoreResult<()>;
        fn secret(space: SpaceId, name: &str) -> StoreResult<Option<Secret>>;
        fn list_secrets(space: SpaceId) -> StoreResult<Vec<Secret>>;
        fn change_secret(space: SpaceId, change: &SecretChange, now: Millis) -> StoreResult<i64>;
        fn change_secret_if(space: SpaceId, change: &SecretChange, present: bool, now: Millis) -> StoreResult<i64>;
        fn change_secrets(space: SpaceId, changes: &[SecretChange], now: Millis) -> StoreResult<i64>;
    }
    DeploymentRepo {
        fn insert_bundle(bundle: &Bundle) -> StoreResult<()>;
        fn bundle(id: BundleId) -> StoreResult<Option<Bundle>>;
        fn bundle_by_hash(space: SpaceId, content_hash: &str) -> StoreResult<Option<Bundle>>;
        fn list_bundles(space: SpaceId) -> StoreResult<Vec<Bundle>>;
        fn delete_bundle(id: BundleId) -> StoreResult<()>;
        fn lock_space(deployment: &Deployment) -> StoreResult<()>;
        fn deployment(id: DeploymentId) -> StoreResult<Option<Deployment>>;
        fn list_deployments(space: SpaceId, before: Option<DeploymentId>, limit: u32) -> StoreResult<Vec<Deployment>>;
        fn list_unfinished_deployments() -> StoreResult<Vec<Deployment>>;
        fn interrupted_deployments_of(node: &NodeId) -> StoreResult<Vec<Deployment>>;
        fn update_deployment(deployment: &Deployment, expected: DeploymentState) -> StoreResult<Deployment>;
        fn update_deployment_proving(deployment: &Deployment, expected: DeploymentState, proves: &crate::model::Proves<'_>) -> StoreResult<Deployment>;
        fn end_deployment(deployment: &Deployment, expected: DeploymentState, notify: &NotifyFacts) -> StoreResult<DeploymentEnd>;
        fn end_deployment_proving(deployment: &Deployment, expected: DeploymentState, proves: &crate::model::Proves<'_>, notify: &NotifyFacts) -> StoreResult<DeploymentEnd>;
        fn insert_change(change: &Change) -> StoreResult<()>;
        fn change(id: ChangeId) -> StoreResult<Option<Change>>;
        fn list_changes(space: SpaceId, before: Option<ChangeId>, limit: u32) -> StoreResult<Vec<Change>>;
        fn list_unfinished_changes() -> StoreResult<Vec<Change>>;
        fn update_change(change: &Change, expected: ChangeState) -> StoreResult<Change>;
        fn insert_version(version: &Version) -> StoreResult<Version>;
        fn version(id: VersionId) -> StoreResult<Option<Version>>;
        fn version_by_number(space: SpaceId, number: i64) -> StoreResult<Option<Version>>;
        fn list_serving_uploaded() -> StoreResult<Vec<ServesUploaded>>;
        fn list_served_trees() -> StoreResult<Vec<ServedTree>>;
        fn deployment_of_version(version: VersionId) -> StoreResult<Option<Deployment>>;
        fn migration_succeeded(version: VersionId) -> StoreResult<bool>;
        fn list_versions(space: SpaceId) -> StoreResult<Vec<Version>>;
        fn delete_version(id: VersionId, now: Millis) -> StoreResult<()>;
    }
    EnvironmentRepo {
        fn insert_environment(environment: &Environment) -> StoreResult<()>;
        fn environment(id: EnvironmentId) -> StoreResult<Option<Environment>>;
        fn environment_by_key(key: &str) -> StoreResult<Option<Environment>>;
        fn list_environments_in_state(state: EnvironmentState) -> StoreResult<Vec<Environment>>;
        fn list_environments_unused_since(cutoff: Millis) -> StoreResult<Vec<Environment>>;
        fn set_environment_state(id: EnvironmentId, revision: i64, state: EnvironmentState, size: Option<i64>, now: Millis) -> StoreResult<Environment>;
        fn touch_environment(id: EnvironmentId, now: Millis) -> StoreResult<()>;
        fn delete_environment(id: EnvironmentId, revision: i64) -> StoreResult<()>;
        fn environment_claim(id: EnvironmentId) -> StoreResult<Option<EnvironmentClaim>>;
        fn claim_environment(id: EnvironmentId, member: &NodeId, now: Millis) -> StoreResult<EnvironmentClaimed>;
        fn finish_environment_claim(id: EnvironmentId, end: &ClaimEnd<'_>, now: Millis) -> StoreResult<Environment>;
        fn release_environment_claim(id: EnvironmentId, number: i64, member: &NodeId, caller: &NodeId, state: EnvironmentState, now: Millis) -> StoreResult<bool>;
        fn claims_of(member: &NodeId) -> StoreResult<Vec<(EnvironmentId, i64)>>;
        fn held_builds() -> StoreResult<Vec<(EnvironmentId, NodeId, i64)>>;
        fn recorded_trees() -> StoreResult<Vec<String>>;
        fn removable_old_trees(cutoff: Millis) -> StoreResult<Vec<OldTree>>;
        fn forget_old_tree(name: &str) -> StoreResult<()>;
        fn claim_cache(cache: &str, member: &NodeId, now: Millis) -> StoreResult<Result<CacheClaim, CacheClaim>>;
        fn release_cache(cache: &str, member: &NodeId) -> StoreResult<bool>;
        fn cache_claim(cache: &str) -> StoreResult<Option<CacheClaim>>;
    }
    LeaseRepo {
        fn acquire_lease(name: &str, holder: &str, ttl: Millis, now: Millis) -> StoreResult<Option<Lease>>;
        fn release_lease(name: &str, holder: &str, now: Millis) -> StoreResult<()>;
        fn hold_lease(name: &str, node: &NodeId, ttl: Duration) -> StoreResult<Leased>;
        fn drop_lease(held: &LeaseHeld) -> StoreResult<()>;
        fn renew_lease(name: &str, node: &NodeId, ttl: Duration) -> StoreResult<Option<LeaseHeld>>;
        fn drop_lease_of(name: &str, node: &NodeId) -> StoreResult<bool>;
    }
    MemberRepo {
        fn members_named(name: &str) -> StoreResult<Vec<(Member, Option<Beat>)>>;
        fn join_member(member: &NewMember, rule: &JoinRule) -> StoreResult<Joined>;
        fn join_member_ending(member: &NewMember, rule: &JoinRule) -> StoreResult<(Joined, Vec<EndedDeployment>)>;
        fn record_member_fingerprints(id: &NodeId, fingerprints: &BTreeMap<String, String>) -> StoreResult<bool>;
        fn activate_member(id: &NodeId) -> StoreResult<MemberActivated>;
        fn confirmation() -> StoreResult<Option<Millis>>;
        fn confirm_several_nodes(by: UserId) -> StoreResult<bool>;
        fn unseen_members() -> StoreResult<Vec<Member>>;
        fn witness_member(joining: &NodeId, by: &NodeId) -> StoreResult<bool>;
        fn beat(id: &NodeId, published: Option<&str>) -> StoreResult<Beaten>;
        fn drain_member(id: &NodeId, deadline: Option<Millis>) -> StoreResult<bool>;
        fn declare_gone(id: &NodeId, seen_beat_at: Millis, lease: &LeaseHeld) -> StoreResult<bool>;
        fn uncleaned_members(node_timeout: Duration) -> StoreResult<Vec<NodeId>>;
        fn clean_member(id: &NodeId, lease: &LeaseHeld) -> StoreResult<Option<GoneReport>>;
        fn leave_member(id: &NodeId, running: bool) -> StoreResult<bool>;
        fn members() -> StoreResult<Vec<(Member, Option<Beat>)>>;
        fn member(id: &NodeId) -> StoreResult<Option<Member>>;
        fn delete_ended_members(before: Millis, lease: &LeaseHeld) -> StoreResult<u64>;
        fn database_now() -> StoreResult<Millis>;
    }
    EventRepo {
        fn insert_events(events: &[Event]) -> StoreResult<()>;
        fn list_events(space: Option<SpaceId>, before: Option<EventId>, limit: u32) -> StoreResult<Vec<Event>>;
        fn delete_events_before(cutoff: Millis) -> StoreResult<u64>;
        fn insert_end_event(deployment: DeploymentId, event: &Event) -> StoreResult<bool>;
        fn end_event_stored(deployment: DeploymentId, kind: &str) -> StoreResult<bool>;
    }
    RunRepo {
        fn insert_run(run: &Run) -> StoreResult<()>;
        fn run(id: RunId) -> StoreResult<Option<Run>>;
        fn list_runs(space: SpaceId, before: Option<RunId>, limit: u32) -> StoreResult<Vec<Run>>;
        fn list_unfinished_runs() -> StoreResult<Vec<Run>>;
        fn list_unfinished_runs_of(space: SpaceId) -> StoreResult<Vec<Run>>;
        fn update_run(run: &Run, expected: RunState) -> StoreResult<Run>;
        fn prune_runs(space: SpaceId, keep: u32, now: Millis) -> StoreResult<Vec<RunId>>;
        fn set_deployment_run(deployment: DeploymentId, run: RunId) -> StoreResult<()>;
        fn request_run(run: &Run, gate: RunGate) -> StoreResult<Admitted>;
        fn take_run(run: &Run, node: &NodeId, gate: TakeGate, deadline: bool) -> StoreResult<Taken>;
        fn update_run_as(run: &Run, expected: RunState, node: &NodeId) -> StoreResult<Run>;
        fn set_run_deadline(run: RunId, node: &NodeId, has: bool) -> StoreResult<bool>;
        fn move_run(run: RunId, from: &NodeId, to: &NodeId) -> StoreResult<bool>;
        fn insert_output(output: &Output) -> StoreResult<()>;
        fn insert_output_as(output: &Output, node: &NodeId) -> StoreResult<bool>;
        fn output(id: OutputId) -> StoreResult<Option<Output>>;
        fn list_outputs(space: SpaceId) -> StoreResult<Vec<Output>>;
        fn current_output(space: SpaceId, variant: &str) -> StoreResult<Option<Output>>;
        fn publish_output(output: OutputId, now: Millis) -> StoreResult<bool>;
        fn publish_output_as(output: OutputId, node: &NodeId, now: Millis) -> StoreResult<bool>;
        fn activate_job_version(space: &Space, output: Option<OutputId>) -> StoreResult<Space>;
        fn activate_job_version_with(space: &Space, output: Option<OutputId>, refresh: &[Run]) -> StoreResult<Activated>;
        fn delete_output(id: OutputId) -> StoreResult<()>;
        fn put_stray_unit(unit: &StrayUnit, now: Millis) -> StoreResult<()>;
        fn stray_units(space: SpaceId, now: Millis) -> StoreResult<Vec<StrayUnit>>;
        fn delete_stray_unit(run: RunId) -> StoreResult<()>;
    }
    IntegrationRepo {
        fn insert_integration(integration: &Integration) -> StoreResult<()>;
        fn integration(id: IntegrationId) -> StoreResult<Option<Integration>>;
        fn integration_by_name(name: &str) -> StoreResult<Option<Integration>>;
        fn list_integrations() -> StoreResult<Vec<Integration>>;
        fn update_integration(integration: &Integration, scopes_changed: bool, now: Millis) -> StoreResult<Integration>;
        fn delete_integration(id: IntegrationId) -> StoreResult<Vec<Connection>>;
        fn count_connections(integration: IntegrationId) -> StoreResult<u64>;
        fn connection(user: UserId, integration: IntegrationId) -> StoreResult<Option<Connection>>;
        fn connection_by_id(id: ConnectionId) -> StoreResult<Option<Connection>>;
        fn list_connections_of_user(user: UserId) -> StoreResult<Vec<Connection>>;
        fn list_connections() -> StoreResult<Vec<Connection>>;
        fn put_connection(connection: &Connection) -> StoreResult<Connection>;
        fn replace_connection_tokens(id: ConnectionId, generation: i64, tokens: &SealedTokens, now: Millis) -> StoreResult<bool>;
        fn set_connection_state(id: ConnectionId, generation: i64, state: ConnectionState, now: Millis) -> StoreResult<bool>;
        fn delete_connection(user: UserId, integration: IntegrationId) -> StoreResult<Option<Connection>>;
        fn source(space: SpaceId) -> StoreResult<Option<Source>>;
        fn put_source(source: &Source) -> StoreResult<Source>;
        fn followed_sources() -> StoreResult<Vec<Source>>;
        fn try_followed_commit(space: SpaceId, revision: i64, commit: &str, now: Millis) -> StoreResult<Option<Source>>;
        fn undo_followed_try(space: SpaceId, tried: &crate::model::Source, before: &crate::model::Source, now: Millis) -> StoreResult<bool>;
        fn note_tried_commit(space: SpaceId, commit: &str, now: Millis) -> StoreResult<()>;
        fn give_up_tried_commit(space: SpaceId, commit: &str, now: Millis) -> StoreResult<bool>;
        fn stop_following(space: SpaceId, revision: Option<i64>, reason: openseat_types::api::sources::FollowStop, now: Millis) -> StoreResult<Option<Source>>;
        fn record_sign_in(user: UserId, at: Millis) -> StoreResult<()>;
        fn last_sign_in(user: UserId) -> StoreResult<Option<Millis>>;
        fn delete_source(space: SpaceId) -> StoreResult<bool>;
        fn set_deployment_source(deployment: DeploymentId, source: &DeploymentSource) -> StoreResult<()>;
        fn deployment_source(deployment: DeploymentId) -> StoreResult<Option<DeploymentSource>>;
        fn version_trigger(version: VersionId) -> StoreResult<openseat_types::api::deployments::DeploymentTrigger>;
        fn version_source(version: VersionId) -> StoreResult<Option<DeploymentSource>>;
        fn attachments(space: SpaceId) -> StoreResult<Vec<Attachment>>;
        fn attachment(space: SpaceId, integration: IntegrationId) -> StoreResult<Option<Attachment>>;
        fn put_attachment(attachment: &Attachment, owner: Owner) -> StoreResult<()>;
        fn delete_attachment(space: SpaceId, integration: IntegrationId, owner: Owner) -> StoreResult<bool>;
        fn owner_changed(space: SpaceId) -> StoreResult<()>;
        fn grant(user: UserId, space: SpaceId, integration: IntegrationId) -> StoreResult<Option<Grant>>;
        fn grant_by_id(id: GrantId) -> StoreResult<Option<Grant>>;
        fn grants_of_user(user: UserId) -> StoreResult<Vec<Grant>>;
        fn put_grant(grant: &Grant) -> StoreResult<()>;
        fn delete_grant(id: GrantId) -> StoreResult<Option<Grant>>;
        fn touch_grant(id: GrantId, now: Millis) -> StoreResult<()>;
        fn space_hub(space: SpaceId) -> StoreResult<SpaceHub>;
        fn set_self_access(space: SpaceId, on: bool, now: Millis) -> StoreResult<()>;
        fn update_title_settings_and_self_access(space: &Space, self_access: Option<bool>) -> StoreResult<Space>;
        fn set_approved(space: SpaceId, approved: &Approved, now: Millis) -> StoreResult<()>;
        fn list_all_secrets() -> StoreResult<Vec<Secret>>;
        fn reseal_secret(space: SpaceId, name: &str, old_key_id: &str, key_id: &str, ciphertext: &[u8]) -> StoreResult<bool>;
        fn reseal_integration_secret(id: IntegrationId, old_key_id: &str, key_id: &str, ciphertext: &[u8]) -> StoreResult<bool>;
        fn reseal_connection(id: ConnectionId, generation: i64, tokens: &SealedTokens) -> StoreResult<bool>;
    }
    ScheduleRepo {
        fn schedule(space: SpaceId) -> StoreResult<Option<ScheduleRow>>;
        fn variant_schedule(space: SpaceId, variant: &str) -> StoreResult<Option<ScheduleRow>>;
        fn space_schedules(space: SpaceId) -> StoreResult<Vec<ScheduleRow>>;
        fn list_schedules() -> StoreResult<Vec<ScheduleRow>>;
        fn due_schedules(now: Millis, mark_above: Millis) -> StoreResult<Vec<ScheduleRow>>;
        fn set_schedule_next(space: SpaceId, variant: &str, revision: i64, next_at: Millis) -> StoreResult<bool>;
        fn forget_schedule_nexts() -> StoreResult<()>;
        fn set_schedule_paused(space: SpaceId, variant: &str, paused: bool, now: Millis) -> StoreResult<Option<ScheduleRow>>;
        fn fire_schedule(space: SpaceId, firing: &Firing, run: Option<&Run>, now: Millis) -> StoreResult<bool>;
        fn fire_run(space: SpaceId, firing: &Firing, run: &Run, gate: RunGate, now: Millis) -> StoreResult<Option<Admitted>>;
        fn reset_schedule_mark(space: SpaceId, variant: &str, expected: Millis, now: Millis) -> StoreResult<bool>;
    }
    MailRepo {
        fn mail_settings(space: SpaceId) -> StoreResult<Option<SpaceMail>>;
        fn variant_mail_settings(space: SpaceId, variant: &str) -> StoreResult<Option<SpaceMail>>;
        fn put_mail_settings(settings: &SpaceMail, expected: i64) -> StoreResult<Option<SpaceMail>>;
        fn end_run(run: &Run, expected: RunState, writes: &EndWrites) -> StoreResult<EndedRun>;
        fn end_run_as(run: &Run, writes: &EndWrites, node: &NodeId, event: Option<&Event>) -> StoreResult<Ended>;
        fn enqueue_follow_mail(space: SpaceId, owner: UserId, commit: &str, reason: ErrorCode, deployment: Option<DeploymentId>, now: Millis) -> StoreResult<()>;
        fn due_mail(now: Millis, limit: u32) -> StoreResult<Vec<OutboxRow>>;
        fn mail_of_run(run: RunId) -> StoreResult<Vec<OutboxRow>>;
        fn mark_mail_done(run: RunId, done: &[String], given_up: i64) -> StoreResult<()>;
        fn delete_mail(ids: &[MailId]) -> StoreResult<()>;
        fn postpone_mail(ids: &[MailId], attempts: i64, next_attempt_at: Millis, done: &[String], given_up: i64) -> StoreResult<()>;
        fn mail_count(space: Option<SpaceId>, hour: Millis) -> StoreResult<MailCount>;
        fn add_mail_count(space: Option<SpaceId>, hour: Millis, add: MailCount) -> StoreResult<MailCount>;
        fn delete_mail_counts_before(hour: Millis) -> StoreResult<u64>;
        fn set_mail_off(user: UserId, off: bool, now: Millis) -> StoreResult<User>;
    }
    HookRepo {
        fn insert_hook(hook: &SpaceHook, max_run_hooks: u32) -> StoreResult<HookMade>;
        fn hook(id: HookId) -> StoreResult<Option<SpaceHook>>;
        fn hook_by_secret_hash(hash: &str) -> StoreResult<Option<SpaceHook>>;
        fn hooks_of_space(space: SpaceId) -> StoreResult<Vec<SpaceHook>>;
        fn run_hooks_of_user(user: UserId) -> StoreResult<Vec<SpaceHook>>;
        fn rotate_hook(id: HookId, rotation: &HookRotation) -> StoreResult<Option<SpaceHook>>;
        fn delete_hook(id: HookId) -> StoreResult<Option<SpaceHook>>;
        fn count_hook_call(id: HookId, hour: Millis, limit: u32) -> StoreResult<HookCounted>;
        fn record_hook_outcome(id: HookId, outcome: &str, now: Millis) -> StoreResult<bool>;
        fn run_hooks_expiring(until: Millis) -> StoreResult<Vec<SpaceHook>>;
        fn tell_hook_expiring(id: HookId) -> StoreResult<bool>;
        fn request_poll(space: SpaceId, now: Millis) -> StoreResult<PollMarked>;
        fn claim_early_poll(space: SpaceId, now: Millis, gap: Millis) -> StoreResult<bool>;
        fn sealed_hooks() -> StoreResult<Vec<SpaceHook>>;
        fn reseal_hook(id: HookId, old_key_id: &str, key_id: &str, ciphertext: &[u8]) -> StoreResult<bool>;
    }
    NotifyRepo {
        fn notify(space: SpaceId) -> StoreResult<Option<SpaceNotify>>;
        fn put_notify(notify: &SpaceNotify, expected: i64, wait: NotifyWait) -> StoreResult<SpaceNotify>;
        fn clear_notify(space: SpaceId, expected: Option<(i64, Millis)>) -> StoreResult<bool>;
        fn enqueue_notify(space: SpaceId, event: &str, payload: &str, now: Millis, caps: &NotifyCaps) -> StoreResult<NotifyEnqueued>;
        fn enqueue_notify_test(space: SpaceId, facts: &NotifyFacts, now: Millis) -> StoreResult<NotifyEnqueued>;
        fn enqueue_deployment_notify(deployment: DeploymentId, facts: &NotifyFacts) -> StoreResult<Vec<(SpaceId, openseat_types::api::hooks::NotifyCap)>>;
        fn tell_notify(space: SpaceId, told: NotifyTold, now: Millis) -> StoreResult<bool>;
        fn notify_rows(space: SpaceId) -> StoreResult<Vec<NotifyRow>>;
        fn due_notify_spaces(now: Millis, lane: Option<crate::model::NotifyLane>, limit: u32) -> StoreResult<Vec<DueNotify>>;
        fn notify_delivered(space: SpaceId, revision: i64, row: DeliveryId, outcome: &str, now: Millis) -> StoreResult<bool>;
        fn notify_retry(space: SpaceId, revision: i64, row: DeliveryId, next_attempt_at: Millis, outcome: &str, now: Millis) -> StoreResult<bool>;
        fn notify_give_up(space: SpaceId, revision: i64, row: DeliveryId, next_attempt_at: Millis, outcome: &str, now: Millis) -> StoreResult<bool>;
        fn give_up_old_notify_rows(written_before: Millis, outcome: &str, now: Millis) -> StoreResult<Vec<(SpaceId, i64)>>;
        fn sealed_notifications() -> StoreResult<Vec<SpaceNotify>>;
        fn reseal_notify(space: SpaceId, which: NotifySealed, old_key_id: &str, key_id: &str, ciphertext: &[u8]) -> StoreResult<bool>;
    }
    SamlRepo {
        fn insert_saml_request(request: &SamlRequest, caps: SamlCaps) -> StoreResult<u64>;
        fn saml_request(key: &str) -> StoreResult<Option<SamlRequest>>;
        fn count_saml_refusal(key: &str, max: u32) -> StoreResult<bool>;
        fn claim_saml_request(key: &str, provider_id: &str, now: Millis) -> StoreResult<bool>;
        fn finish_saml_sign_in(provider_id: &str, assertion_id: &str, replay_until: Millis, session: Option<&Session>, now: Millis) -> StoreResult<SamlFinish>;
        fn delete_expired_saml_rows(now: Millis) -> StoreResult<u64>;
    }
    RoleRepo {
        fn list_roles() -> StoreResult<Vec<RoleRow>>;
        fn role(kind: RoleKind, key: &str) -> StoreResult<Option<RoleRow>>;
        fn role_by_name(kind: RoleKind, name: &str) -> StoreResult<Option<RoleRow>>;
        fn role_use(kind: RoleKind, key: &str) -> StoreResult<RoleUse>;
        fn group_server_roles() -> StoreResult<Vec<(GroupId, String)>>;
        fn access_revision() -> StoreResult<i64>;
        fn insert_role(role: &RoleRow) -> StoreResult<Written>;
        fn update_role(role: &RoleRow) -> StoreResult<Written>;
        fn delete_role(kind: RoleKind, key: &str, revision: i64, replace_with: Option<&str>, now: Millis) -> StoreResult<DeletedRole>;
        fn tokens_of_role(kind: RoleKind, key: &str, now: Millis, limit: u32) -> StoreResult<(Vec<Token>, u64)>;
        fn set_group_server_role(group: GroupId, group_revision: i64, role: Option<(&str, i64)>, now: Millis) -> StoreResult<Written>;
        fn write_group(write: GroupWrite<'_>) -> StoreResult<GroupWritten>;
    }
    GalaxyRepo {
        fn insert_galaxy(galaxy: &Galaxy, owner: &GalaxyMember, max: u32) -> StoreResult<()>;
        fn galaxy(id: GalaxyId) -> StoreResult<Option<Galaxy>>;
        fn galaxy_by_name(name: &str) -> StoreResult<Option<Galaxy>>;
        fn list_galaxies() -> StoreResult<Vec<Galaxy>>;
        fn update_galaxy(galaxy: &Galaxy) -> StoreResult<Galaxy>;
        fn delete_galaxy(id: GalaxyId, revision: i64) -> StoreResult<()>;
        fn galaxy_counts(id: GalaxyId) -> StoreResult<GalaxyCounts>;
        fn galaxy_members(id: GalaxyId) -> StoreResult<Vec<GalaxyMember>>;
        fn put_galaxy_member(member: &GalaxyMember, expected: i64, role_revision: i64) -> StoreResult<GalaxyMember>;
        fn delete_galaxy_member(galaxy: GalaxyId, principal: Principal, expected: i64, now: Millis) -> StoreResult<bool>;
        fn galaxy_roles_of_user(user: UserId) -> StoreResult<Vec<(GalaxyId, String)>>;
        fn galaxy_roles_of_group(group: GroupId) -> StoreResult<Vec<(GalaxyId, String)>>;
        fn ownerless_galaxies() -> StoreResult<Vec<(GalaxyId, GalaxyName)>>;
        fn names_with_a_galaxys_prefix() -> StoreResult<Vec<String>>;
        fn insert_space_in_galaxy(space: &Space, creator: UserId) -> StoreResult<()>;
        fn move_space(space: SpaceId, revision: i64, to: MoveTo, now: Millis, events: &MoveEvents) -> StoreResult<MovedSpace>;
        fn put_offer(offer: &SpaceOffer) -> StoreResult<()>;
        fn delete_offer(space: SpaceId, read: Option<&SpaceOffer>) -> StoreResult<Option<SpaceOffer>>;
        fn offer(space: SpaceId) -> StoreResult<Option<SpaceOffer>>;
        fn offers_to(user: UserId, now: Millis) -> StoreResult<Vec<SpaceOffer>>;
        fn offers_in(galaxy: GalaxyId, now: Millis) -> StoreResult<Vec<SpaceOffer>>;
    }
    VolumeRepo {
        fn insert_volume(volume: &Volume, room: Option<u64>) -> StoreResult<()>;
        fn allocate_volume_group(id: VolumeId, first: u32, last: u32) -> StoreResult<Option<u32>>;
        fn volume(id: VolumeId) -> StoreResult<Option<Volume>>;
        fn volume_by_name(galaxy: GalaxyId, name: &str) -> StoreResult<Option<Volume>>;
        fn volumes_of(galaxy: GalaxyId) -> StoreResult<Vec<Volume>>;
        fn volumes_in(states: &[VolumeState]) -> StoreResult<Vec<Volume>>;
        fn step_volume(id: VolumeId, from: VolumeState, step: VolumeStep, now: Millis) -> StoreResult<Volume>;
        fn resize_volume(id: VolumeId, revision: i64, quota: u64, room: Option<u64>, now: Millis) -> StoreResult<Volume>;
        fn set_shared_writers(id: VolumeId, revision: i64, on: bool, now: Millis) -> StoreResult<Volume>;
        fn delete_volume(id: VolumeId, revision: i64, delete_after: Millis, now: Millis) -> StoreResult<Volume>;
        fn restore_volume(id: VolumeId, revision: i64, now: Millis) -> StoreResult<Volume>;
        fn put_mount(mount: &VolumeMountRow, space_revision: i64) -> StoreResult<Space>;
        fn delete_mount(volume: VolumeId, space: SpaceId, space_revision: i64, now: Millis) -> StoreResult<Space>;
        fn mounts_of_space(space: SpaceId) -> StoreResult<Vec<(VolumeMountRow, Volume)>>;
        fn mounts_of_volume(volume: VolumeId) -> StoreResult<Vec<VolumeMountRow>>;
        fn former_users(volume: Option<VolumeId>) -> StoreResult<Vec<FormerUser>>;
        fn forget_former_user(user: &FormerUser) -> StoreResult<bool>;
    }
    HostAccountRepo {
        fn reserve_login_attempts(keys: &[(String, IpAddr, AttemptPolicy)], now: Millis) -> StoreResult<LoginReservations>;
        fn identities_conflicting(provider: &str, prefix: &str, suffix: &str) -> StoreResult<Vec<Identity>>;
    }
    VariantRepo {
        fn gone_variants(space: SpaceId) -> StoreResult<Vec<GoneVariant>>;
        fn purge_gone_variants(now: Millis) -> StoreResult<Vec<PurgedVariant>>;
    }
    BackendRepo {
        fn sync_backends(configured: &[(String, String)], now: Millis) -> StoreResult<Vec<KindClash>>;
        fn record_backends_at_start(start: BackendsAtStart<'_>) -> StoreResult<AtStart>;
        fn assign_before_first_start(name: &str, by: Option<&str>, now: Millis) -> StoreResult<Option<u64>>;
        fn backends() -> StoreResult<Vec<BackendRow>>;
        fn backend_state(name: &str) -> StoreResult<Option<BackendState>>;
        fn set_backend_state(name: &str, state: BackendState, by: Option<UserId>, now: Millis) -> StoreResult<BackendRow>;
        fn unassigned() -> StoreResult<u64>;
        fn assign_unassigned(name: &str, now: Millis) -> StoreResult<u64>;
        fn space_backend(space: SpaceId) -> StoreResult<Option<String>>;
        fn version_backend(version: VersionId) -> StoreResult<Option<String>>;
        fn run_backend(run: RunId) -> StoreResult<Option<String>>;
        fn environment_backend(key: &str) -> StoreResult<Option<String>>;
        fn record_space_backend(space: SpaceId, name: &str) -> StoreResult<String>;
        fn set_space_backend(space: SpaceId, from: &str, to: &str) -> StoreResult<()>;
        fn update_space_moved(space: &Space, from: &str, to: &str) -> StoreResult<Space>;
        fn move_queued_runs(space: SpaceId, to: &str, version: VersionId, number: i64, now: Millis) -> StoreResult<u64>;
        fn spaces_on(name: &str) -> StoreResult<Vec<SpaceId>>;
        fn space_counts() -> StoreResult<BTreeMap<String, u64>>;
        fn record_protections(check: &ProtectionCheck) -> StoreResult<()>;
        fn protections(name: &str) -> StoreResult<Option<ProtectionCheck>>;
    }
    RebuildRepo {
        fn insert_rebuild(rebuild: &RebuildRow, spaces: &[RebuildSpaceRow]) -> StoreResult<bool>;
        fn rebuild(id: RebuildId) -> StoreResult<Option<(RebuildRow, Vec<RebuildSpaceRow>)>>;
        fn running_rebuild() -> StoreResult<Option<(RebuildRow, Vec<RebuildSpaceRow>)>>;
        fn update_rebuild_space(row: &RebuildSpaceRow, now: Millis) -> StoreResult<()>;
        fn finish_rebuild(id: RebuildId, state: RebuildState, now: Millis) -> StoreResult<RebuildRow>;
        fn end_rebuild(id: RebuildId, state: RebuildState, waiting: RebuildSpaceState, reason: &str, now: Millis) -> StoreResult<(RebuildRow, Vec<RebuildSpaceRow>)>;
        fn unsettled_rebuilds() -> StoreResult<Vec<(RebuildRow, Vec<RebuildSpaceRow>)>>;
        fn next_rebuild(rebuild: &RebuildRow) -> StoreResult<Option<RebuildRow>>;
    }
    ImageRepo {
        fn record_image(image: &ImageRow) -> StoreResult<()>;
        fn images(backend: &str) -> StoreResult<Vec<ImageRow>>;
        fn image(backend: &str, image_id: &str) -> StoreResult<Option<ImageRow>>;
        fn image_use(image_id: &str) -> StoreResult<ImageUseCount>;
        fn versions_stored() -> StoreResult<bool>;
        fn forget_images(backend: &str, on_host: &[String]) -> StoreResult<u64>;
        fn images_needed() -> StoreResult<Vec<String>>;
    }
    RemoteRepo {
        fn insert_remote_instance(row: &RemoteInstance) -> StoreResult<bool>;
        fn insert_counted_remote_instance(row: &RemoteInstance, room: &Room) -> StoreResult<Inserted>;
        fn remote_instance(id: &InstanceId) -> StoreResult<Option<RemoteInstance>>;
        fn remote_instances(backend: Option<&str>, open_only: bool) -> StoreResult<Vec<RemoteInstance>>;
        fn change_remote_instance(id: &InstanceId, member_id: &str, epoch: i64, change: &RemoteChange) -> StoreResult<bool>;
        fn take_remote_instance(id: &InstanceId, from: (&str, i64), member_id: &str, owner_name: &str, epoch: i64) -> StoreResult<Option<RemoteInstance>>;
        fn highest_remote_epoch() -> StoreResult<i64>;
        fn delete_ended_remote_instances(ended_before: Millis) -> StoreResult<u64>;
        fn set_member_pod(row: &MemberPod) -> StoreResult<()>;
        fn member_pod(member_id: &str) -> StoreResult<Option<MemberPod>>;
        fn remote_sweep(backend: &str) -> StoreResult<Option<RemoteSweep>>;
        fn set_remote_sweep(row: &RemoteSweep) -> StoreResult<()>;
    }
    DashboardRepo {
        fn insert_dashboard_code(code: &DashboardCode) -> StoreResult<()>;
        fn use_dashboard_code(code_hash: &str, now: Millis) -> StoreResult<Option<DashboardCode>>;
        fn issue_dashboard_token(token: &Token, session: SessionId, replaces: Option<TokenId>, now: Millis) -> StoreResult<DashboardIssue>;
        fn dashboard_binding(token: TokenId) -> StoreResult<Option<DashboardBinding>>;
        fn end_dashboard_tokens(session: SessionId) -> StoreResult<u64>;
        fn delete_expired_dashboard(now: Millis) -> StoreResult<u64>;
    }
    ReviewRepo {
        fn insert_review(review: &Review, max_waiting: i64, now: Millis) -> StoreResult<bool>;
        fn review(id: &str) -> StoreResult<Option<Review>>;
        fn use_review(id: &str, session: SessionId, now: Millis) -> StoreResult<Option<Review>>;
        fn finish_review(id: &str, outcome: &str, now: Millis) -> StoreResult<()>;
        fn prove_review(id: &str, session: SessionId, user: UserId, now: Millis) -> StoreResult<bool>;
        fn review_proof(id: &str, session: SessionId, user: UserId) -> StoreResult<Option<Millis>>;
        fn empty_expired_reviews(now: Millis) -> StoreResult<u64>;
        fn empty_running_reviews() -> StoreResult<u64>;
        fn delete_expired_reviews(before: Millis) -> StoreResult<u64>;
    }
    RemainsRepo {
        fn delete_space_leaving(id: SpaceId, revision: i64, remains: &[Remain], event: &Event) -> StoreResult<bool>;
        fn insert_remain(remain: &Remain) -> StoreResult<bool>;
        fn list_remains(limit: u32) -> StoreResult<Vec<Remain>>;
        fn remains_of(space: SpaceId) -> StoreResult<Vec<Remain>>;
        fn note_remain_try(remain: &Remain, at: Millis, error: &str) -> StoreResult<()>;
        fn delete_remain(remain: &Remain) -> StoreResult<bool>;
        fn update_rebuild_space_remains(row: &RebuildSpaceRow, now: Millis, written: &[Remain], ended: &[Remain]) -> StoreResult<()>;
    }
    PlacementRepo {
        fn claim_place(claim: &PlaceClaim) -> StoreResult<Claimed>;
        fn release_place(node: &NodeId, space: SpaceId, version: VersionId, wanted: i64, user: Option<UserId>) -> StoreResult<()>;
        fn shrink_place(node: &NodeId, space: SpaceId, version: VersionId, wanted: i64, min: u32, user: Option<UserId>) -> StoreResult<bool>;
        fn restamp_place(node: &NodeId, space: SpaceId, version: VersionId, from: i64, to: i64, max: u32) -> StoreResult<Restamped>;
        fn declare_place(space: SpaceId, wanted: i64, min: u32) -> StoreResult<i64>;
        fn make_place(space: SpaceId) -> StoreResult<i64>;
        fn raise_wanted(space: SpaceId, min: u32) -> StoreResult<i64>;
        fn set_own_entries(node: &NodeId, running: &[RunningPlaces], unseen: &Unseen) -> StoreResult<Vec<Dropped>>;
        fn entries_of(space: SpaceId) -> StoreResult<Vec<Entry>>;
        fn entries_all() -> StoreResult<Vec<Entry>>;
        fn below_minimum() -> StoreResult<Vec<BelowMinimum>>;
        fn wanted_of(spaces: &[SpaceId]) -> StoreResult<Vec<(SpaceId, i64)>>;
        fn placement_of(space: SpaceId) -> StoreResult<Option<PlacementRow>>;
        fn bound_instance(space: SpaceId, user: UserId) -> StoreResult<Option<NodeId>>;
        fn hold_space(space: SpaceId, node: &NodeId) -> StoreResult<Option<NodeId>>;
        fn free_space(space: SpaceId, node: &NodeId) -> StoreResult<bool>;
        fn holder_of(space: SpaceId) -> StoreResult<Option<NodeId>>;
        fn own_nodes_of(space: SpaceId) -> StoreResult<Option<openseat_types::settings::Nodes>>;
        fn spaces_held_by(node: &NodeId) -> StoreResult<Vec<SpaceId>>;
        fn free_ended_holder(space: SpaceId, node: &NodeId, lease: &LeaseHeld) -> StoreResult<bool>;
        fn take_back_spaces(from: &NodeId, to: &NodeId, within: std::time::Duration) -> StoreResult<Vec<SpaceId>>;
        fn free_drained_holder(space: SpaceId, node: &NodeId) -> StoreResult<bool>;
    }
}
