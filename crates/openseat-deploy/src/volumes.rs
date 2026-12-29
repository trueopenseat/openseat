//! Volumes of galaxies (galaxies, §5): made, resized, deleted, restored,
//! mounted, measured, and looked after.
//!
//! Every act takes its step in the store first and touches the tree after
//! it, so that a crash leaves a row that says what is still to be done. The
//! look [`Deployer::tick_volumes`] does it, on whichever node has the lease.
//!
//! A tree is removed only when the hold is over and nothing uses it. The
//! store refuses to delete a volume that a space mounts, and remembers, with
//! the write that ends a mount, whose units may still have it. When none of
//! them can be left is found by [`Deployer::still_used`]; where that cannot
//! be told, the volume counts as used for a set time ([`FORMER_KEPT`]).

use crate::retention::{LEASE_TTL, Renewed, clock_ms};
use crate::util::{internal, io_error};
use crate::{Deployer, locked};
use openseat_store::model::{
    BackendRow, Beat, CHANGE_RUNS_AT_MOST_MS, Change, EndedWhy, FormerUser, LeaseHeld, Member,
    MemberState, Millis, NodeId, Owner, Run, Space, SpaceKind, VOLUME_BEFORE_A_BACKEND,
    VOLUME_ON_ANOTHER_BACKEND, Volume, VolumeMountRow, VolumeStep,
};
use openseat_store::repo::{Store, StoreError};
use openseat_types::api::galaxies::{QuotaMethod, VolumeState};
use openseat_types::api::runs::RunState;
use openseat_types::config::BackendKind;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::event::Event;
use openseat_types::galaxies::VolumeName;
use openseat_types::id::{EventId, GalaxyId, SpaceId, UserId, VolumeId};
use openseat_types::settings::{Concurrency, Identity, SettingsFor, resolve_for};
use openseat_types::spec::{VolumeMount, check_mount_target};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub use openseat_exec::backend::VolumeUse;

/// The lease under which volumes are looked after. Not that of the hourly
/// clean-up: a volume is measured for minutes, and more often.
pub const LEASE: &str = "volumes";

/// How often a node looks after the volumes, if it gets the lease. What is
/// due then is decided by the times in the rows.
pub const LOOK_EVERY: Duration = Duration::from_secs(60);

/// How long the creation of a volume's tree may take.
const CREATION_LIMIT: Duration = Duration::from_secs(10 * 60);

/// A volume that is `creating` for longer was left by a node that is gone.
const CREATION_LEFT: Duration = Duration::from_secs(20 * 60);

/// How long a request waits for the measure that follows its change. The
/// measure goes on after it.
const MEASURE_WAIT: Duration = Duration::from_secs(10);

/// How long a creation waits for the removal of its first attempt, before it
/// makes another one of the same name.
const REMOVAL_WAIT: Duration = Duration::from_secs(10);

/// How long a measure is good enough for whoever asks next, and at least as
/// long as it took: a volume of very many files that somebody changes again
/// and again keeps its backend busy for half of the time at most.
/// One that failed is kept for this time only.
const MEASURE_KEPT: Duration = Duration::from_secs(60);

/// How far the clocks of two nodes may differ where the time that one wrote
/// is compared with the time that the other wrote.
const CLOCKS_APART: Duration = Duration::from_secs(60);

/// How long the former mount of a space counts when the store cannot tell
/// whether its units are gone: the space was deleted, with the places of its
/// instances; a node was declared gone, whose places are not counted any
/// more; or a node came back and ends instances that have no place. A node
/// compares what it runs with its places every 60 seconds, and an instance
/// without a place drains for at most the space's `drain_timeout`, 30
/// minutes unless the space says another. Both, and as much again. A longer
/// `drain_timeout`, and a node that stays cut off for longer, are not waited
/// for: the second writer would have to wait for ever.
pub const FORMER_KEPT: Duration = Duration::from_secs(60 * 60);

/// How long a former mount counts for a node that stopped and left its
/// instances running, when it does not come back. After that it is for the
/// administrator to have switched the host off.
pub const LEFT_RUNNING_KEPT: Duration = Duration::from_secs(24 * 60 * 60);

/// How long a look begins work on further volumes: enough for a removal and
/// a measure that both hang, and one volume more.
const LOOK_LIMIT: Duration = Duration::from_secs(35 * 60);

/// A look ends after so many volumes that kept it waiting for as long as
/// they may.
const HANGING_AT_MOST: usize = 3;

/// How long a look works on one volume before it goes on with the next. The
/// work goes on without it.
const VOLUME_LIMIT: Duration = Duration::from_secs(10 * 60);

/// The same for a volume that is to be removed. On some backends a removal
/// waits up to 330 seconds for its turn and may walk through the volume
/// twice, for 300 seconds each: that is no backend that hangs.
const REMOVAL_LIMIT: Duration = Duration::from_secs(20 * 60);

/// How long a hard quota that this process has set counts as set. Another
/// node may have set another one meanwhile.
const QUOTA_KNOWN_FOR: Duration = Duration::from_secs(60 * 60);

/// A removal that waits or fails for longer is said in an event.
const REMOVAL_LATE: Duration = Duration::from_secs(24 * 60 * 60);

/// How often a quota is set again because another one was stored meanwhile.
const QUOTA_TRIES: usize = 8;

/// The kind of which each backend keeps volumes of its own, with groups of
/// its own; a volume of another kind is one of the host (GX-65).
const KEPT_BY_ONE_BACKEND: &str = "podman";

/// The kind that shows a program every file as its own user sees it.
pub const WITHOUT_SEPARATION: &str = "process";

const SEVERAL_WRITERS: &str = "several processes may write to the volume at once: SQLite and \
     other databases in files need one writer and a file system with working locks, and the Hub \
     offers no lock";
const ON_NFS: &str = "the volumes are on NFS, where the locks of SQLite are not safe";
const READ_ONLY_NOT_KEPT: &str = "a backend of the kind `process` does not keep a program from \
     writing to a volume that is mounted read-only";

/// Who asks for an act, and from where, for its event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct By {
    pub user: UserId,
    pub client: Option<IpAddr>,
}

impl From<UserId> for By {
    fn from(user: UserId) -> Self {
        Self { user, client: None }
    }
}

/// A volume to be made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewVolume {
    pub galaxy: GalaxyId,
    pub name: VolumeName,
    pub kind: BackendKind,
    /// The backend entry, for the kind `podman` only.
    pub backend: Option<String>,
    /// In bytes.
    pub quota: u64,
    pub shared_writers: bool,
}

/// How a volume that is to be made would be kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptVolume {
    /// The backend that makes it.
    backend: String,
    groups: Option<openseat_types::config::IdRange>,
    pub method: QuotaMethod,
    /// Whether the quota is only counted where the hard one cannot be set.
    pub or_measured: bool,
}

/// What of a volume is to change; what is absent is kept.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VolumeChange {
    /// In bytes.
    pub quota: Option<u64>,
    pub shared_writers: Option<bool>,
}

/// A mount to be made, or another path or mode for the one there is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewMount {
    pub volume: VolumeId,
    pub space: SpaceId,
    /// The revision of the space that the caller read.
    pub revision: i64,
    /// Where the space sees the volume, under `/mnt`.
    pub path: String,
    pub read_only: bool,
}

/// What one look after the volumes did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VolumesReport {
    /// Whether this node had the lease; without it nothing was done.
    pub lease_held: bool,
    /// Whether the look stopped because the lease may have been lost.
    pub stopped: bool,
    pub measured: u64,
    /// Creations that no node goes on with, given up.
    pub abandoned: u64,
    /// Volumes whose tree and row are gone.
    pub removed: u64,
    /// Volumes that are due to be removed and are kept, and why.
    pub waiting: Vec<String>,
    pub errors: Vec<String>,
}

/// What this process knows of volumes, beside the store.
#[derive(Default)]
pub(crate) struct Known {
    /// The volumes that a task of this process makes.
    making: Mutex<HashSet<VolumeId>>,
    /// The hard quotas that this process has set.
    quotas: Mutex<HashMap<VolumeId, SetQuota>>,
    /// The volumes on which a task of a look works, which may outlast it.
    looking: Mutex<HashSet<VolumeId>>,
    /// The volumes that kept a look waiting for as long as it may: the next
    /// looks come to them last.
    slow: Mutex<HashSet<VolumeId>>,
    /// The volumes whose removal gave way to other work of the backend.
    busy: Mutex<HashSet<VolumeId>>,
    /// The last measure of each volume.
    walks: Mutex<HashMap<VolumeId, Walk>>,
    /// The volumes that are measured again once their last measure is no
    /// longer kept.
    again: Mutex<HashSet<VolumeId>>,
    /// The spaces whose mounts changed and whose units this node has not
    /// yet replaced, each with the number of its last change.
    changing: Mutex<HashMap<SpaceId, u64>>,
    changes: AtomicU64,
    /// The volumes that wait to be removed and of which the log has it.
    said: Mutex<HashSet<VolumeId>>,
    /// Those of which an event says that they wait for too long, with the
    /// time from which they do: a volume restored may be deleted again.
    late: Mutex<HashSet<(VolumeId, Millis)>>,
}

/// A hard quota that was set: from which row, and when.
#[derive(Clone, Copy, PartialEq, Eq)]
struct SetQuota {
    bytes: i64,
    revision: i64,
    at: Millis,
}

/// A measure of a volume, which walks through all of its files.
enum Walk {
    Going,
    Found(Found),
}

/// What a walk through a volume found.
#[derive(Clone)]
struct Found {
    holds: Result<VolumeUse>,
    /// When the walk began. What was written before that is counted; of what
    /// was written while it went on, some may be missing.
    begun: Millis,
    /// It is good enough for whoever asks until then.
    until: Millis,
    /// Whether it is of an earlier walk.
    kept: bool,
}

/// A walk in [`Known::walks`], which is forgotten when it is dropped
/// without an end.
struct Walking<'a>(&'a Known, VolumeId);

impl Drop for Walking<'_> {
    fn drop(&mut self) {
        let mut walks = locked(&self.0.walks);
        if matches!(walks.get(&self.1), Some(Walk::Going)) {
            walks.remove(&self.1);
        }
    }
}

/// What a creation that was given up leaves.
enum Left {
    /// The row, until its tree is removed.
    Removing(Box<Volume>),
    /// No row, and perhaps a tree that was made after the row went.
    LateTree(VolumeId),
    /// The store did not answer, or the volume became ready: it is as its
    /// row says.
    Unknown,
}

/// A mark in [`Known::looking`], taken out when dropped.
struct Looking<S: Store + 'static>(Deployer<S>, VolumeId);

impl<S: Store + 'static> Drop for Looking<S> {
    fn drop(&mut self) {
        locked(&self.0.inner.volumes.looking).remove(&self.1);
    }
}

/// A mark in [`Known::making`], taken out when dropped.
struct Making<'a>(&'a Known, VolumeId);

impl Drop for Making<'_> {
    fn drop(&mut self) {
        locked(&self.0.making).remove(&self.1);
    }
}

fn millis(duration: Duration) -> Millis {
    Millis::try_from(duration.as_millis()).unwrap_or(Millis::MAX)
}

fn coded(code: ErrorCode, message: impl Into<String>) -> Error {
    Error::new(code, message)
}

fn not_measured(id: VolumeId, e: &Error) {
    tracing::info!(volume = %id, code = %e.code, "not measured: {}", e.message);
}

fn no_volume(id: VolumeId) -> Error {
    coded(
        ErrorCode::VolumeNotFound,
        format!("there is no volume `{id}`; it may have been removed"),
    )
}

fn is_busy(error: &Error) -> bool {
    matches!(
        openseat_exec::error::Error::of(error),
        Some(openseat_exec::error::Error::Busy(_))
    )
}

/// Whether the error says that nobody looked at the volume, so that it says
/// nothing of the volume: this node may not work now, or its backend is not
/// here or stopped, or the file system of the volumes does not answer.
fn nobody_looked(error: &Error) -> bool {
    use openseat_exec::error::Error as Exec;
    matches!(
        Exec::of(error),
        Some(Exec::Busy(_) | Exec::Stopped(_) | Exec::Missing(_))
    ) || matches!(
        error.code,
        ErrorCode::NodeDraining
            | ErrorCode::StorageDatabaseUnavailable
            | ErrorCode::BackendMissing
            | ErrorCode::BackendUnknown
            | ErrorCode::BackendStopped
            | ErrorCode::VolumeUnsupported
    )
}

/// What a person is told when a backend cannot keep volumes, or no quota.
/// The backend's own words can name directories of the host: they are for
/// the log, and for an administrator.
fn to_a_person(backend: &str, error: Error) -> Error {
    let what = match error.code {
        ErrorCode::VolumeUnsupported => "keep volumes now",
        ErrorCode::VolumeQuotaUnavailable => "keep a quota",
        _ => return error,
    };
    tracing::warn!(backend, code = %error.code, "the backend cannot {what}: {}", error.message);
    let mut said = format!(
        "the backend `{backend}` cannot {what}; ask an administrator, who sees the reason in \
         `openseat-hub check` and `openseat admin status`"
    );
    if error.code == ErrorCode::VolumeQuotaUnavailable {
        said.push_str(
            ", and can allow quotas that are only measured with `storage.measured_quotas = true`",
        );
    }
    coded(error.code, said)
}

/// The number of bytes as the store holds it.
fn quota_of(bytes: u64) -> Result<i64> {
    match i64::try_from(bytes) {
        Ok(bytes) if bytes > 0 => Ok(bytes),
        _ => Err(coded(
            ErrorCode::RequestInvalid,
            "the quota of a volume is above 0 and below 8 EiB",
        )),
    }
}

/// Why spaces cannot use a volume in this state, to follow what it is called.
fn why_unusable(state: VolumeState) -> Option<(ErrorCode, &'static str)> {
    match state {
        VolumeState::Ready | VolumeState::OverQuota => None,
        VolumeState::Creating => Some((
            ErrorCode::DeployInProgress,
            "is still being made; try again when it is ready",
        )),
        VolumeState::Deleting => Some((
            ErrorCode::VolumeNotFound,
            "is deleted; restore it first, while it can be",
        )),
        VolumeState::Removing => Some((ErrorCode::VolumeNotFound, "is being removed")),
        VolumeState::Unknown => Some((
            ErrorCode::VolumeUnsupported,
            "is in a state this release does not know; use a node of the newer release",
        )),
    }
}

/// Refuses a volume that spaces cannot use, by its state. For who named the
/// volume: the refusal names it.
fn usable(volume: &Volume) -> Result<()> {
    match why_unusable(volume.state) {
        None => Ok(()),
        Some((code, why)) => Err(coded(code, format!("the volume `{}` {why}", volume.name))),
    }
}

/// Adds what was made to the detail of an error, beside what is in it. A
/// detail that is no object holds no more, and stays as it is.
fn note_in_detail(error: &mut Error, what: &str, made: bool) {
    let detail = error.detail.get_or_insert_with(|| json!({}));
    if let Some(detail) = detail.as_object_mut() {
        detail.insert(what.to_owned(), json!(made));
    }
}

/// Refuses to restore a volume that is not deleted, or whose time is over.
fn restorable(volume: &Volume, now: Millis) -> Result<()> {
    if volume.state != VolumeState::Deleting || volume.delete_after.is_none_or(|at| at <= now) {
        return Err(match volume.state {
            VolumeState::Ready | VolumeState::OverQuota => coded(
                ErrorCode::ConflictRevision,
                format!("the volume `{}` is not deleted", volume.name),
            ),
            VolumeState::Deleting => coded(
                ErrorCode::VolumeNotFound,
                format!(
                    "the volume `{}` can no longer be restored: its time is over",
                    volume.name
                ),
            ),
            _ => usable(volume).err().unwrap_or_else(|| changed(volume)),
        });
    }
    Ok(())
}

/// Whether `member` is an earlier member of the node that asks, which `me` is
/// the member of now: what it ran, this process has adopted. The name alone
/// does not say so, since a new host can take the name of one that was cut
/// off and still runs; but where one node `alone` has the database (SQLite).
/// After a restart of the host nothing proves that it is the same one.
fn earlier_of(me: Option<&Member>, member: &Member, alone: bool) -> bool {
    me.is_some_and(|me| {
        me.id != member.id
            && me.name == member.name
            && member.created_at < me.created_at
            && (alone || member.host.is_same_host(&me.host))
    })
}

/// The other member that may still run instances of which the store says
/// nothing, why, and until when it is waited for: of several the one that is
/// waited for longest. `None` as the time: for as long as it says so.
///
/// A member that has just joined counts whether or not an earlier one of its
/// name is known: after a copy to another database, or a day after its end,
/// that one is forgotten.
fn may_run_on<'a>(
    members: &'a [(Member, Option<Beat>)],
    me: &str,
    alone: bool,
    now: Millis,
) -> Option<(&'a Member, &'static str, Option<Millis>)> {
    let after = |since: Millis, wait| since.saturating_add(millis(wait));
    let asks = members.iter().map(|(m, _)| m).find(|m| m.id.0 == me);
    let others = members
        .iter()
        .filter(|(m, _)| m.id.0 != me && !earlier_of(asks, m, alone));
    let found = others.filter_map(|(member, beat)| {
        let (why, until) = match (member.state, member.ended_why) {
            (MemberState::Gone, Some(EndedWhy::Succeeded))
            | (MemberState::Left, Some(EndedWhy::Stopped)) => return None,
            (MemberState::Gone, _) => (
                "was declared gone",
                after(member.ended_at.unwrap_or(now), FORMER_KEPT),
            ),
            (MemberState::Left, _) => {
                let left = after(member.ended_at.unwrap_or(now), LEFT_RUNNING_KEPT);
                // It came back, and was up for long enough.
                let back = members
                    .iter()
                    .map(|(later, _)| later)
                    .filter(|later| later.name == member.name)
                    .filter(|later| later.created_at > member.created_at)
                    .map(|later| (after(later.created_at, FORMER_KEPT), later.ended_at))
                    .filter(|(known, ended)| ended.is_none_or(|ended| *known <= ended))
                    .map(|(known, _)| known)
                    .min();
                (
                    "stopped and left its instances running",
                    back.map_or(left, |back| back.min(left)),
                )
            }
            _ if beat.as_ref().is_some_and(Beat::may_run_unseen) => {
                let says = "says that it may run instances which it cannot count, such as those \
                            of a backend that does not answer";
                return Some((member, says, None));
            }
            _ => (
                "started a short time ago and may still be ending instances of before",
                after(member.created_at, FORMER_KEPT),
            ),
        };
        (until > now).then_some((member, why, Some(until)))
    });
    found.max_by_key(|(_, _, until)| until.unwrap_or(Millis::MAX))
}

/// Whether the row of a volume says that another change came first.
fn changed(volume: &Volume) -> Error {
    coded(
        ErrorCode::ConflictRevision,
        format!(
            "the volume `{}` changed meanwhile; look at it again",
            volume.name
        ),
    )
}

fn over_quota(volume: &Volume, what: &str) -> Error {
    coded(
        ErrorCode::VolumeOverQuota,
        format!(
            "the volume `{}` holds more than its quota, or could not be measured; {what} once it \
             holds less",
            volume.name
        ),
    )
}

/// The size in bytes of the file system that `dir` is on, or will be on
/// when it is made, and whether it is NFS. It looks in the threads for
/// volumes: a file system that does not answer takes none of those of the
/// data directory.
async fn file_system_of(dir: &Path) -> Result<(u64, bool)> {
    const NFS: i64 = 0x6969;
    let dir = dir.to_path_buf();
    openseat_types::shared::volumes::look(move || {
        let mut at = dir.as_path();
        loop {
            match rustix::fs::statvfs(at) {
                Ok(size) => {
                    let nfs = rustix::fs::statfs(at)?.f_type == NFS;
                    return Ok((size.f_blocks.saturating_mul(size.f_frsize), nfs));
                }
                Err(rustix::io::Errno::NOENT) => match at.parent() {
                    Some(parent) => at = parent,
                    None => return Err(rustix::io::Errno::NOENT.into()),
                },
                Err(e) => return Err(e.into()),
            }
        }
    })
    .await
    .map_err(|e| match e.kind() {
        std::io::ErrorKind::TimedOut => coded(
            ErrorCode::VolumeUnsupported,
            "the file system of the volumes does not answer; try again, and ask an administrator \
             when it stays so",
        ),
        _ => io_error(
            "the size of the file system of the volumes cannot be read",
            &e,
        ),
    })
}

impl<S: Store + 'static> Deployer<S> {
    fn volume_event(
        &self,
        kind: &str,
        volume: &Volume,
        by: Option<By>,
        mut detail: serde_json::Value,
    ) -> Event {
        detail["galaxy_id"] = json!(volume.galaxy_id.to_string());
        detail["volume"] = json!({ "id": volume.id.to_string(), "name": volume.name });
        let event = Event::new(kind, self.now()).detail(detail);
        match by {
            Some(by) => event.actor(by.user, by.client),
            None => event,
        }
    }

    fn say(&self, kind: &str, volume: &Volume, by: Option<By>, detail: serde_json::Value) {
        let event = self.volume_event(kind, volume, by, detail);
        self.inner.events.record(event);
    }

    /// The volume as it is stored; `volume.not_found` without it.
    async fn stored_volume(&self, id: VolumeId) -> Result<Volume> {
        self.inner
            .store
            .volume(id)
            .await?
            .ok_or_else(|| no_volume(id))
    }

    /// Runs an act in a task of its own: a caller that goes away leaves
    /// nothing half done.
    async fn whole<T, F>(&self, what: &str, act: F) -> Result<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T>> + Send + 'static,
    {
        tokio::spawn(act)
            .await
            .map_err(|e| internal(format!("{what} stopped: {e}")))?
    }

    /// The backend of this Hub that keeps volumes of `kind`: the one named,
    /// or, of the kinds that have one, the one of the kind.
    async fn volume_backend(&self, kind: &str, named: Option<&str>) -> Result<Option<String>> {
        let recorded: Vec<BackendRow> = self.inner.store.backends().await?;
        Ok(self
            .inner
            .backends
            .names()
            .into_iter()
            .find(|name| {
                named.is_none_or(|named| named == *name)
                    && recorded
                        .iter()
                        .any(|row| row.name == *name && row.kind == kind)
            })
            .map(str::to_owned))
    }

    /// The backend that keeps this volume; `backend.missing` when this Hub
    /// does not have it.
    async fn backend_of_volume(&self, volume: &Volume) -> Result<String> {
        self.volume_backend(&volume.kind, volume.backend.as_deref())
            .await?
            .ok_or_else(|| {
                let name = volume.backend.as_deref().unwrap_or(&volume.kind);
                openseat_exec::error::Error::Missing(name.to_owned()).into()
            })
    }

    /// How a new volume would be kept: the first refusals of
    /// [`Deployer::create_volume`], which writes nothing before them. The
    /// limits of the galaxy and the room on the disk are the store's.
    pub async fn check_new_volume(&self, new: &NewVolume) -> Result<KeptVolume> {
        let inner = &self.inner;
        quota_of(new.quota)?;
        let kind = new.kind.as_str();
        let of_one = kind == KEPT_BY_ONE_BACKEND;
        if of_one != new.backend.is_some() {
            return Err(coded(
                ErrorCode::RequestInvalid,
                if of_one {
                    format!("a volume of the kind `{kind}` is kept by one backend; name it")
                } else {
                    format!(
                        "a volume of the kind `{kind}` is not kept by one backend; name none, \
                         only the kind"
                    )
                },
            ));
        }
        let name = self.volume_backend(kind, new.backend.as_deref()).await?;
        let Some(name) = name else {
            return Err(coded(
                ErrorCode::VolumeUnsupported,
                match &new.backend {
                    Some(named) => {
                        format!("this Hub has no backend `{named}` of the kind `{kind}`")
                    }
                    None => format!("this Hub has no backend of the kind `{kind}`"),
                },
            ));
        };
        let support = inner.backends.volume_support(&name).await?;
        let refused = |code| {
            let reason = support.reason.clone().unwrap_or_default();
            to_a_person(&name, coded(code, reason))
        };
        if !support.volumes {
            return Err(refused(ErrorCode::VolumeUnsupported));
        }
        let groups = inner.config.volumes.groups.get(&name).cloned();
        if of_one && groups.is_none() {
            return Err(coded(
                ErrorCode::VolumeUnsupported,
                format!(
                    "the backend `{name}` has no `volume_gids`, from which a volume gets its group"
                ),
            ));
        }
        let measured = inner.config.volumes.measured_quotas;
        let method = if support.hard_quota {
            QuotaMethod::Hard
        } else if measured {
            QuotaMethod::Measured
        } else {
            return Err(refused(ErrorCode::VolumeQuotaUnavailable));
        };
        Ok(KeptVolume {
            backend: name,
            groups,
            method,
            or_measured: method == QuotaMethod::Hard && measured,
        })
    }

    /// Makes a volume: its row, and then its tree (GX-23). It is `ready`
    /// when this returns; on an error there is none, or one that is being
    /// removed. The caller has asked whether the account may, and whether
    /// every node knows galaxies.
    ///
    /// The quota is a hard one where the backend can, and otherwise a
    /// measured one where `storage.measured_quotas` allows it (GX-29).
    pub async fn create_volume(&self, new: NewVolume, by: impl Into<By>) -> Result<Volume> {
        let (deployer, by) = (self.clone(), by.into());
        self.whole("the creation of the volume", async move {
            deployer.made(new, by).await
        })
        .await
    }

    async fn made(&self, new: NewVolume, by: By) -> Result<Volume> {
        let inner = &self.inner;
        let quota = quota_of(new.quota)?;
        let kind = new.kind.as_str();
        let KeptVolume {
            backend: name,
            groups,
            mut method,
            ..
        } = self.check_new_volume(&new).await?;
        let (room, _) = file_system_of(&inner.config.volumes.dir).await?;
        let measured = inner.config.volumes.measured_quotas;
        loop {
            let now = self.now();
            let volume = Volume {
                id: VolumeId::new(),
                created_at: now,
                updated_at: now,
                revision: 1,
                galaxy_id: new.galaxy,
                name: new.name.to_string(),
                kind: kind.to_owned(),
                backend: new.backend.clone(),
                quota_bytes: quota,
                method,
                shared_writers: new.shared_writers,
                state: VolumeState::Creating,
                group_id: None,
                project_id: None,
                used_bytes: None,
                unshared_files: None,
                measured_at: None,
                delete_after: None,
            };
            let id = volume.id;
            locked(&inner.volumes.making).insert(id);
            let _making = Making(&inner.volumes, id);
            match inner.store.insert_volume(&volume, Some(room)).await {
                Ok(()) => {}
                // It may be stored all the same.
                Err(StoreError::Unavailable(_))
                    if inner.store.volume(id).await.ok().flatten().is_some() => {}
                Err(StoreError::NotFound) => {
                    return Err(coded(
                        ErrorCode::GalaxyNotFound,
                        "there is no such galaxy; it may have been deleted",
                    ));
                }
                Err(StoreError::NameTaken) => {
                    return Err(coded(
                        ErrorCode::ConflictNameTaken,
                        format!(
                            "the galaxy has a volume `{}` already, or one of that name is being \
                             removed; choose another name",
                            new.name
                        ),
                    ));
                }
                Err(e) => return Err(e.into()),
            }
            let failed = match self.make_tree(&volume, &name, groups.as_ref()).await {
                Ok(made) => {
                    self.set_known_quota(&made);
                    let detail = json!({
                        "kind": made.kind,
                        "backend": made.backend,
                        "quota": made.quota_bytes,
                        "method": made.method,
                        "shared_writers": made.shared_writers,
                    });
                    self.say("volume.created", &made, Some(by), detail);
                    return Ok(made);
                }
                Err(failed) => failed,
            };
            let (left, given_up) = self.abandon(id, &failed).await;
            let only_the_quota = failed.code == ErrorCode::VolumeQuotaUnavailable;
            let quota_refused = only_the_quota && method == QuotaMethod::Hard;
            // The next attempt needs the name.
            if quota_refused && measured && self.is_soon_removed(&left, &failed).await {
                method = QuotaMethod::Measured;
                continue;
            }
            // Said of the last attempt.
            if given_up {
                self.say_create_failed(&volume, Some(by), &failed);
            }
            let mut failed = failed;
            // Whatever stopped it: there is no volume. `Unknown` says nothing.
            if !matches!(left, Left::Unknown) {
                note_in_detail(&mut failed, "made", false);
            }
            match left {
                Left::Removing(_) => failed.message.push_str(
                    ". The volume was not made; what was made of it is removed in the next \
                     minutes, and its name is free after that",
                ),
                // Nobody else knows of the tree. The caller does not wait.
                Left::LateTree(_) if !(quota_refused && measured) => {
                    let (deployer, why) = (self.clone(), failed.clone());
                    tokio::spawn(async move { deployer.remove_late_tree(id, &why).await });
                }
                _ => {}
            }
            return Err(failed);
        }
    }

    /// Removes what a creation left, for a while: whether it is gone. The
    /// removal goes on without the caller, and the next looks go on with one
    /// that failed.
    async fn is_soon_removed(&self, left: &Left, why: &Error) -> bool {
        let (deployer, why) = (self.clone(), why.clone());
        let removal = match left {
            Left::Unknown => return false,
            Left::LateTree(id) => {
                let id = *id;
                tokio::spawn(async move { deployer.remove_late_tree(id, &why).await })
            }
            Left::Removing(volume) => {
                // No look makes a removal beside it.
                if !locked(&self.inner.volumes.looking).insert(volume.id) {
                    return false;
                }
                let (looking, volume) = (Looking(deployer, volume.id), volume.clone());
                tokio::spawn(async move { looking.0.is_removed(&volume).await })
            }
        };
        tokio::select! {
            gone = removal => gone.unwrap_or(false),
            () = self.inner.clock.sleep(REMOVAL_WAIT) => false,
        }
    }

    /// Asks the backend for the tree of a volume that is `creating`, and
    /// makes the volume `ready`.
    async fn make_tree(
        &self,
        volume: &Volume,
        backend: &str,
        groups: Option<&openseat_types::config::IdRange>,
    ) -> Result<Volume> {
        let inner = &self.inner;
        let id = volume.id;
        let mut group = None;
        if let Some(range) = groups.filter(|_| volume.kind == KEPT_BY_ONE_BACKEND) {
            let [first, last] = *range;
            group = inner.store.allocate_volume_group(id, first, last).await?;
            if group.is_none() {
                return Err(coded(
                    ErrorCode::VolumeUnsupported,
                    format!("all groups of the `volume_gids` of the backend `{backend}` are taken"),
                ));
            }
        }
        let quota = u64::try_from(volume.quota_bytes).unwrap_or(0);
        let hard = volume.method == QuotaMethod::Hard;
        let made = tokio::select! {
            made = inner.backends.create_volume(backend, id, quota, hard, group) => {
                made.map_err(|e| to_a_person(backend, e))?
            }
            () = inner.clock.sleep(CREATION_LIMIT) => {
                return Err(internal(format!(
                    "the backend `{backend}` did not make the volume in time"
                )));
            }
        };
        let step = VolumeStep::Made {
            group_id: made.group_id,
            project_id: made.project_id,
        };
        let stored = inner
            .store
            .step_volume(id, VolumeState::Creating, step, self.now())
            .await;
        match stored {
            Ok(ready) => Ok(ready),
            // Whether it was stored is read again.
            Err(e @ StoreError::Unavailable(_)) => match inner.store.volume(id).await {
                Ok(Some(row)) if row.state == VolumeState::Ready => Ok(row),
                _ => Err(e.into()),
            },
            Err(StoreError::Conflict | StoreError::NotFound) => Err(internal(
                "the creation of the volume took so long that another node gave it up",
            )),
            Err(e) => Err(e.into()),
        }
    }

    fn say_create_failed(&self, volume: &Volume, by: Option<By>, why: &Error) {
        let detail = json!({ "message": why.message });
        let event = self.volume_event("volume.create_failed", volume, by, detail);
        self.inner.events.record(event.reason(why.code));
    }

    /// Gives up a creation: the row says so, and what was made is removed
    /// after that. A volume that became `ready` all the same is left as it
    /// is. What is left of it, and whether it was this call that gave it up.
    async fn abandon(&self, id: VolumeId, why: &Error) -> (Left, bool) {
        let store = &self.inner.store;
        let step = store
            .step_volume(id, VolumeState::Creating, VolumeStep::Abandoned, self.now())
            .await;
        match step {
            Ok(volume) => (Left::Removing(Box::new(volume)), true),
            Err(e @ (StoreError::Conflict | StoreError::NotFound | StoreError::Unavailable(_))) => {
                // The answer was lost, and the step may be this one.
                let lost = matches!(e, StoreError::Unavailable(_));
                match store.volume(id).await {
                    // Another node gave it up. The tree may have been made
                    // after that node looked for it.
                    Ok(Some(row)) if row.state == VolumeState::Removing => {
                        (Left::Removing(Box::new(row)), lost)
                    }
                    Ok(None) => (Left::LateTree(id), lost),
                    _ => (Left::Unknown, false),
                }
            }
            Err(e) => {
                tracing::warn!(volume = %id, "a creation could not be given up ({}): {e}", why.message);
                (Left::Unknown, false)
            }
        }
    }

    /// [`Deployer::remove_tree_of`] of a creation that was given up: whether
    /// nothing is left of it. What is, the next look removes.
    async fn is_removed(&self, volume: &Volume) -> bool {
        match self.remove_tree_of(volume).await {
            Ok(kept) => kept.is_none(),
            Err(e) => {
                tracing::warn!(
                    volume = %volume.id,
                    code = %e.code,
                    "what was made of the volume is not removed yet: {}",
                    e.message
                );
                false
            }
        }
    }

    /// The row went while the backend was still making the tree. No space
    /// has ever had the volume, and its id is not used again.
    async fn remove_late_tree(&self, id: VolumeId, why: &Error) -> bool {
        tracing::warn!(volume = %id, "the volume was given up while it was made: {}", why.message);
        for name in self.inner.backends.names() {
            let support = self.inner.backends.volume_support(name).await;
            if support.is_ok_and(|support| support.volumes)
                && let Err(e) = self.inner.backends.remove_volume(name, id).await
            {
                tracing::warn!(volume = %id, backend = name, "its tree is left: {}", e.message);
                return false;
            }
        }
        true
    }

    /// Removes the tree of a volume that is `removing`, and then its row.
    /// `None` when both are gone, or why the volume is kept for now.
    async fn remove_tree_of(&self, volume: &Volume) -> Result<Option<String>> {
        let inner = &self.inner;
        // One that a person deleted: asked again, right before.
        let deleted = volume.delete_after.is_some();
        if deleted && let Some(used) = self.first_user_of(volume).await? {
            return Ok(Some(used));
        }
        let name = self.backend_of_volume(volume).await?;
        match inner.backends.remove_volume(&name, volume.id).await {
            Ok(_) => {}
            Err(e) if is_busy(&e) => {
                locked(&inner.volumes.busy).insert(volume.id);
                return Ok(Some(e.message));
            }
            Err(e) => return Err(to_a_person(&name, e)),
        }
        let step = VolumeStep::Removed;
        let from = VolumeState::Removing;
        match inner
            .store
            .step_volume(volume.id, from, step, self.now())
            .await
        {
            Ok(_) => {
                locked(&inner.volumes.quotas).remove(&volume.id);
                locked(&inner.volumes.said).remove(&volume.id);
                locked(&inner.volumes.walks).remove(&volume.id);
                locked(&inner.volumes.late).retain(|(id, _)| *id != volume.id);
                if deleted {
                    self.say("volume.removed", volume, None, json!({}));
                }
                Ok(None)
            }
            // Another node was first.
            Err(StoreError::NotFound) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Gives a volume another quota, or lets several spaces write to it or
    /// only one, and says what to beware of. A lower quota is refused while
    /// the volume is over the one it has.
    ///
    /// A hard quota is stored first and set after it. When the backend
    /// cannot set it, the answer says so, and it is tried again.
    pub async fn resize_volume(
        &self,
        id: VolumeId,
        revision: i64,
        change: VolumeChange,
        by: impl Into<By>,
    ) -> Result<(Volume, Vec<String>)> {
        let (deployer, by) = (self.clone(), by.into());
        self.whole("the change of the volume", async move {
            deployer.resized(id, revision, change, by).await
        })
        .await
    }

    async fn resized(
        &self,
        id: VolumeId,
        revision: i64,
        change: VolumeChange,
        by: By,
    ) -> Result<(Volume, Vec<String>)> {
        let store = &self.inner.store;
        let before = self.stored_volume(id).await?;
        if before.revision != revision {
            return Err(changed(&before));
        }
        let (quota, shared) = self.asked_of(&before, change).await?;
        let mut now = before.clone();
        if let Some(quota) = quota {
            let (room, _) = file_system_of(&self.inner.config.volumes.dir).await?;
            let bytes = u64::try_from(quota).unwrap_or(0);
            let stored = store
                .resize_volume(id, now.revision, bytes, Some(room), self.now())
                .await;
            now = match stored {
                Ok(stored) => stored,
                Err(e) => return Err(self.not_changed(id, e).await),
            };
        }
        if let Some(on) = shared {
            let stored = store
                .set_shared_writers(id, now.revision, on, self.now())
                .await;
            now = match stored {
                Ok(stored) => stored,
                Err(e) => {
                    // Another writer came after the question.
                    let several = if !on && matches!(e, StoreError::Conflict) {
                        self.refuse_several_writers(&now).await.err()
                    } else {
                        None
                    };
                    let mut e = match several {
                        Some(several) => several,
                        None => self.not_changed(id, e).await,
                    };
                    if quota.is_some() {
                        let warnings = self.after_resize(&now, &before, by).await;
                        e.message =
                            format!("the quota is changed, and not the writers: {}", e.message);
                        for warning in warnings {
                            e.message.push_str(". Beware: ");
                            e.message.push_str(&warning);
                        }
                        note_in_detail(&mut e, "quota_made", true);
                    }
                    return Err(e);
                }
            };
        }
        if now.revision == before.revision {
            return Ok((now, Vec::new()));
        }
        let mut warnings = self.after_resize(&now, &before, by).await;
        if shared == Some(true) {
            warnings.extend(self.several_writers().await);
        }
        // What the measure made of it.
        let now = store.volume(id).await?.unwrap_or(now);
        Ok((now, warnings))
    }

    /// What of the change is one, or why it is refused.
    async fn asked_of(
        &self,
        before: &Volume,
        change: VolumeChange,
    ) -> Result<(Option<i64>, Option<bool>)> {
        usable(before)?;
        let quota = change.quota.map(quota_of).transpose()?;
        let quota = quota.filter(|quota| *quota != before.quota_bytes);
        if quota.is_some_and(|quota| quota < before.quota_bytes)
            && before.state == VolumeState::OverQuota
        {
            return Err(over_quota(before, "lower the quota"));
        }
        let shared = change
            .shared_writers
            .filter(|on| *on != before.shared_writers);
        if shared == Some(false) {
            self.refuse_several_writers(before).await?;
        }
        Ok((quota, shared))
    }

    /// The refusals of [`Deployer::resize_volume`] that come before its first
    /// write, and what it would warn of. False when it would change nothing.
    pub async fn check_volume_change(
        &self,
        volume: &Volume,
        change: VolumeChange,
    ) -> Result<(bool, Vec<String>)> {
        let (quota, shared) = self.asked_of(volume, change).await?;
        let warnings = match shared {
            Some(true) => self.several_writers().await,
            _ => Vec::new(),
        };
        Ok((quota.is_some() || shared.is_some(), warnings))
    }

    /// What to beware of where several spaces may write.
    pub async fn several_writers(&self) -> Vec<String> {
        let mut warnings = vec![SEVERAL_WRITERS.to_owned()];
        warnings.extend(self.on_nfs().await);
        warnings
    }

    /// Refuses that one space alone writes to the volume while several do, or
    /// one does and another one that did may still.
    async fn refuse_several_writers(&self, volume: &Volume) -> Result<()> {
        let mounts = self.inner.store.mounts_of_volume(volume.id).await?;
        let writers: Vec<_> = mounts.iter().filter(|m| !m.read_only).collect();
        match writers[..] {
            [] => Ok(()),
            [one] => {
                let used = self.users_of(volume, true, Some(one.space_id)).await?.pop();
                used.map_or(Ok(()), |used| Err(coded(ErrorCode::VolumeInUse, used)))
            }
            _ => Err(self.in_use(volume, &mounts, "write to", true).await),
        }
    }

    /// Sets the quota that is stored, measures the volume, and says so.
    async fn after_resize(&self, now: &Volume, before: &Volume, by: By) -> Vec<String> {
        let mut warnings = Vec::new();
        self.say(
            "volume.resized",
            now,
            Some(by),
            json!({
                "quota": now.quota_bytes,
                "former_quota": before.quota_bytes,
                "shared_writers": now.shared_writers,
            }),
        );
        if now.quota_bytes == before.quota_bytes {
            return warnings;
        }
        if let Err(e) = self.set_quota(now.id).await {
            tracing::warn!(volume = %now.id, code = %e.code, "the quota is not set yet: {}", e.message);
            warnings.push(format!(
                "the new quota is stored and not in force yet, and is tried again: {}",
                e.message
            ));
        }
        self.measure_after(now.id).await;
        warnings
    }

    fn set_known_quota(&self, volume: &Volume) {
        if volume.method == QuotaMethod::Hard {
            let set = SetQuota {
                bytes: volume.quota_bytes,
                revision: volume.revision,
                at: self.now(),
            };
            locked(&self.inner.volumes.quotas).insert(volume.id, set);
        }
    }

    /// Whether this process set the quota from the row as it is, not long
    /// ago.
    fn quota_is_set(&self, volume: &Volume) -> bool {
        let set = locked(&self.inner.volumes.quotas).get(&volume.id).copied();
        set.is_some_and(|set| {
            (set.bytes, set.revision) == (volume.quota_bytes, volume.revision)
                && set.at.saturating_add(millis(QUOTA_KNOWN_FOR)) > self.now()
        })
    }

    /// Makes the backend keep the hard quota that is stored. Two changes at
    /// once, on two nodes, end with the one stored last: each reads the row
    /// again after it has set what it read.
    async fn set_quota(&self, id: VolumeId) -> Result<()> {
        for _ in 0..QUOTA_TRIES {
            let row = self.stored_volume(id).await?;
            if row.method != QuotaMethod::Hard {
                return Ok(());
            }
            usable(&row)?;
            let name = self.backend_of_volume(&row).await?;
            let quota = u64::try_from(row.quota_bytes).unwrap_or(0);
            self.inner
                .backends
                .resize_volume(&name, id, quota, true)
                .await
                .map_err(|e| to_a_person(&name, e))?;
            if self.stored_volume(id).await?.quota_bytes == row.quota_bytes {
                self.set_known_quota(&row);
                return Ok(());
            }
        }
        Err(coded(
            ErrorCode::DeployInProgress,
            "the quota of the volume is being changed again and again",
        ))
    }

    /// Why the store changed nothing of a volume, for the caller.
    async fn not_changed(&self, id: VolumeId, refused: StoreError) -> Error {
        match refused {
            StoreError::Conflict => match self.stored_volume(id).await {
                Ok(row) => usable(&row).err().unwrap_or_else(|| changed(&row)),
                Err(e) => e,
            },
            StoreError::NotFound => no_volume(id),
            other => other.into(),
        }
    }

    /// `volume.in_use`, with the names of the spaces.
    async fn in_use(
        &self,
        volume: &Volume,
        mounts: &[VolumeMountRow],
        how: &str,
        writers: bool,
    ) -> Error {
        let mut names = Vec::new();
        for mount in mounts.iter().filter(|m| !writers || !m.read_only) {
            names.push(self.said_space(mount.space_id).await);
        }
        names.sort();
        coded(
            ErrorCode::VolumeInUse,
            format!(
                "these spaces {how} the volume `{}`: {}",
                volume.name,
                names.join(", ")
            ),
        )
        .with_detail(json!({ "spaces": names }))
    }

    async fn said_space(&self, id: SpaceId) -> String {
        match self.inner.store.space(id).await {
            Ok(Some(space)) => space.name.to_string(),
            _ => id.to_string(),
        }
    }

    /// How long the data of a deleted volume stays.
    pub fn volume_hold(&self) -> Duration {
        self.inner.config.volumes.hold
    }

    /// The refusals of [`Deployer::delete_volume`].
    pub async fn check_volume_deletion(&self, volume: &Volume) -> Result<()> {
        usable(volume)?;
        let mounts = self.inner.store.mounts_of_volume(volume.id).await?;
        if mounts.is_empty() {
            return Ok(());
        }
        Err(self.in_use(volume, &mounts, "mount", false).await)
    }

    /// Deletes a volume that no space mounts. Its data stays for
    /// `galaxies.volume_hold`, and the volume can be restored for as long.
    pub async fn delete_volume(
        &self,
        id: VolumeId,
        revision: i64,
        by: impl Into<By>,
    ) -> Result<Volume> {
        let (deployer, by) = (self.clone(), by.into());
        self.whole("the deletion of the volume", async move {
            deployer.deleted(id, revision, by).await
        })
        .await
    }

    async fn deleted(&self, id: VolumeId, revision: i64, by: By) -> Result<Volume> {
        let store = &self.inner.store;
        let before = self.stored_volume(id).await?;
        if before.revision != revision {
            return Err(changed(&before));
        }
        self.check_volume_deletion(&before).await?;
        let now = self.now();
        let until = now.saturating_add(millis(self.inner.config.volumes.hold));
        let mut stored = store.delete_volume(id, revision, until, now).await;
        if matches!(stored, Err(StoreError::Unavailable(_)))
            && let Ok(Some(row)) = store.volume(id).await
            && row.state == VolumeState::Deleting
            && (row.revision, row.delete_after) == (revision + 1, Some(until))
        {
            // Only its answer was lost.
            stored = Ok(row);
        }
        match stored {
            Ok(deleted) => {
                let detail = json!({ "delete_after": until });
                self.say("volume.deleted", &deleted, Some(by), detail);
                Ok(deleted)
            }
            Err(StoreError::InUse) => {
                let mounts = store.mounts_of_volume(id).await?;
                Err(self.in_use(&before, &mounts, "mount", false).await)
            }
            Err(e) => Err(self.not_changed(id, e).await),
        }
    }

    /// The refusals of [`Deployer::restore_volume`].
    pub fn check_volume_restoration(&self, volume: &Volume) -> Result<()> {
        restorable(volume, self.now())
    }

    /// Restores a deleted volume before its hold is over, and measures it.
    pub async fn restore_volume(
        &self,
        id: VolumeId,
        revision: i64,
        by: impl Into<By>,
    ) -> Result<Volume> {
        let (deployer, by) = (self.clone(), by.into());
        self.whole("the restoration of the volume", async move {
            deployer.restored(id, revision, by).await
        })
        .await
    }

    async fn restored(&self, id: VolumeId, revision: i64, by: By) -> Result<Volume> {
        let store = &self.inner.store;
        let before = self.stored_volume(id).await?;
        if before.revision != revision {
            return Err(changed(&before));
        }
        let now = self.now();
        restorable(&before, now)?;
        let mut stored = store.restore_volume(id, revision, now).await;
        if matches!(stored, Err(StoreError::Unavailable(_)))
            && let Ok(Some(row)) = store.volume(id).await
            && row.state == VolumeState::Ready
            && (row.revision, row.updated_at) == (revision + 1, now)
        {
            stored = Ok(row);
        }
        match stored {
            Ok(restored) => {
                self.say("volume.restored", &restored, Some(by), json!({}));
                self.measure_after(id).await;
                Ok(store.volume(id).await?.unwrap_or(restored))
            }
            Err(e) => Err(self.not_changed(id, e).await),
        }
    }

    /// Measures a volume now and stores what it found (GX-29, GX-32).
    /// `deploy.in_progress` while the volume, or another of its backend, is
    /// being measured or changed: nothing is stored then. A measure of a
    /// moment ago is not made again: what it found is the answer.
    ///
    /// A volume with a measured quota that cannot be measured counts as over
    /// its quota.
    pub async fn measure_volume(&self, id: VolumeId) -> Result<VolumeUse> {
        let deployer = self.clone();
        self.whole("the measure of the volume", async move {
            deployer.measured(id).await
        })
        .await
    }

    async fn measured(&self, id: VolumeId) -> Result<VolumeUse> {
        self.found_in(id).await?.holds
    }

    /// [`Deployer::measured`], with when that was found.
    async fn found_in(&self, id: VolumeId) -> Result<Found> {
        let volume = self.stored_volume(id).await?;
        usable(&volume)?;
        let name = self.backend_of_volume(&volume).await?;
        let walked = self.walk(&name, &volume).await?;
        let found = &walked.holds;
        if found.as_ref().is_err_and(nobody_looked) {
            return Ok(walked);
        }
        // Another node may have measured it since, by a clock that is apart
        // from this one: a kept measure replaces only what is surely older,
        // and one made now only not what is surely newer. A time further
        // ahead than clocks may be is of a clock that was wrong.
        let (now, apart) = (self.now(), millis(CLOCKS_APART));
        let ahead = volume
            .measured_at
            .is_some_and(|at| at > now.saturating_add(apart));
        let replaces = if ahead {
            Millis::MAX
        } else if walked.kept {
            walked.begun.saturating_sub(apart)
        } else {
            walked.begun.saturating_add(apart)
        };
        let step = VolumeStep::Measured {
            used_bytes: found.as_ref().ok().map(|holds| holds.bytes),
            unshared_files: found.as_ref().ok().map(|holds| holds.unshared),
            at: walked.begun,
            replaces,
        };
        let store = &self.inner.store;
        let stored = store.step_volume(id, volume.state, step, now).await;
        match stored {
            Ok(after) if after.state != volume.state => {
                if after.state == VolumeState::OverQuota {
                    let mut detail =
                        json!({ "quota": after.quota_bytes, "used": after.used_bytes });
                    if let Err(e) = found {
                        detail["message"] = json!(e.message);
                    }
                    let mut event = self.volume_event("volume.over_quota", &after, None, detail);
                    if let Err(e) = found {
                        event = event.reason(e.code);
                    }
                    self.inner.events.record(event);
                } else {
                    tracing::info!(volume = %id, "the volume is within its quota again");
                }
            }
            // Its state changed meanwhile: what was found is of before.
            Ok(_) | Err(StoreError::Conflict | StoreError::NotFound) => {}
            Err(e) => return Err(e.into()),
        }
        Ok(walked)
    }

    /// What the backend finds in the volume, or found a moment ago. One walk
    /// through a volume goes on at a time.
    async fn walk(&self, backend: &str, volume: &Volume) -> Result<Found> {
        let known = &self.inner.volumes;
        let begun = self.now();
        {
            let mut walks = locked(&known.walks);
            match walks.get(&volume.id) {
                Some(Walk::Going) => {
                    let what = format!("the volume `{}`", volume.name);
                    return Err(openseat_exec::error::busy(&what, "it is being measured"));
                }
                Some(Walk::Found(found)) if found.until > begun => return Ok(found.clone()),
                _ => walks.insert(volume.id, Walk::Going),
            };
        }
        let _walking = Walking(known, volume.id);
        let holds = self
            .inner
            .backends
            .measure_volume(backend, volume.id)
            .await
            .map_err(|e| to_a_person(backend, e));
        let ended = self.now();
        let mut kept = millis(MEASURE_KEPT);
        if holds.is_ok() {
            kept = kept.max(ended.saturating_sub(begun));
        }
        let found = Found {
            holds,
            begun,
            until: ended.saturating_add(kept),
            kept: false,
        };
        if !found.holds.as_ref().is_err_and(nobody_looked) {
            let walk = Walk::Found(Found {
                kept: true,
                ..found.clone()
            });
            locked(&known.walks).insert(volume.id, walk);
        }
        Ok(found)
    }

    /// Measures a volume after a change of it, for a while, and then without
    /// the caller. A measure that fails is made again by the next look. What
    /// a kept one found is of before the change, so the volume is measured
    /// again once that is no longer kept.
    async fn measure_after(&self, id: VolumeId) {
        let deployer = self.clone();
        let measuring = tokio::spawn(async move {
            match deployer.found_in(id).await {
                Ok(found) => {
                    if found.kept {
                        deployer.measure_again(id, found.until);
                    }
                    if let Err(e) = found.holds {
                        not_measured(id, &e);
                    }
                }
                Err(e) => not_measured(id, &e),
            }
        });
        tokio::select! {
            _ = measuring => {}
            () = self.inner.clock.sleep(MEASURE_WAIT) => {}
        }
    }

    /// Measures a volume at that time, once however often it is asked for.
    fn measure_again(&self, id: VolumeId, at: Millis) {
        if !locked(&self.inner.volumes.again).insert(id) {
            return;
        }
        let deployer = self.clone();
        tokio::spawn(async move {
            let wait = u64::try_from(at.saturating_sub(deployer.now())).unwrap_or(0);
            let clock = &deployer.inner.clock;
            clock.sleep(Duration::from_millis(wait)).await;
            locked(&deployer.inner.volumes.again).remove(&id);
            if deployer.inner.dispatcher.is_shut_down() {
                return;
            }
            if let Err(e) = deployer.measured(id).await {
                not_measured(id, &e);
            }
        });
    }

    /// The volumes a unit of the space mounts, as they are stored now. A
    /// volume that spaces cannot use is refused: the unit does not start. The
    /// refusal is kept with deployments, runs and events, whose readers need
    /// not read the settings of the space: it names no volume, and the log of
    /// the server does.
    pub(crate) async fn mounts_of(&self, space: SpaceId) -> Result<Vec<(VolumeName, VolumeMount)>> {
        let mut mounts = Vec::new();
        for (mount, volume) in self.inner.store.mounts_of_space(space).await? {
            if let Some((code, why)) = why_unusable(volume.state) {
                tracing::warn!(
                    %space, volume = %volume.id,
                    "a unit does not start: the volume `{}` {why}", volume.name
                );
                return Err(coded(code, format!("a volume that the space mounts {why}")));
            }
            let name = volume.name.parse().map_err(|e| {
                internal(format!(
                    "the stored name of the volume `{}` is not valid: {e}",
                    volume.id
                ))
            })?;
            mounts.push((
                name,
                VolumeMount {
                    volume_id: volume.id,
                    target: mount.path.into(),
                    read_only: mount.read_only,
                },
            ));
        }
        Ok(mounts)
    }

    async fn on_nfs(&self) -> Option<String> {
        let (_, nfs) = file_system_of(&self.inner.config.volumes.dir).await.ok()?;
        nfs.then(|| ON_NFS.to_owned())
    }

    /// Whether several units of the space may run at once; where that cannot
    /// be read, they may.
    async fn may_run_several(&self, space: &Space) -> bool {
        let Some(id) = space.active_version_id else {
            return false;
        };
        let job = space.kind == SpaceKind::Job;
        let config = &self.inner.config;
        let settings = match self.inner.store.version(id).await {
            Ok(Some(version)) if version.not_understood.is_none() => resolve_for(
                if job {
                    SettingsFor::Job
                } else {
                    SettingsFor::Service
                },
                &space.settings,
                version.plan.defaults(),
                &config.server_defaults,
                &config.operator_limits,
            )
            .ok(),
            _ => None,
        };
        settings.is_none_or(|settings| {
            if job {
                settings.concurrency == Concurrency::Allow
            } else {
                settings.max_instances > 1 || settings.identity == Identity::Start
            }
        })
    }

    /// Mounts a volume in a space of its galaxy, or changes where and how it
    /// is mounted, and replaces the instances of the space (GX-24). With the
    /// change that does so, or without one when no instance runs, and with
    /// what to beware of (GX-32). The caller has asked for both permissions,
    /// and whether every node knows galaxies.
    ///
    /// The mount is stored first, and stays when the instances cannot be
    /// replaced: that is tried again.
    ///
    /// A new writer is refused while another space writes, by its mount or
    /// by what still runs of it, unless the writers are shared.
    pub async fn mount(
        &self,
        mount: NewMount,
        by: impl Into<By>,
    ) -> Result<(Option<Change>, Vec<String>)> {
        let (deployer, by) = (self.clone(), by.into());
        self.whole("the mount of the volume", async move {
            deployer.mounted(mount, by).await
        })
        .await
    }

    /// The space and the volume of a mount, unless it is refused before
    /// anything is written.
    async fn mount_asked(&self, new: &NewMount) -> Result<(Space, Volume)> {
        let store = &self.inner.store;
        check_mount_target(Path::new(&new.path))
            .map_err(|why| coded(ErrorCode::VolumePathInvalid, why))?;
        // The space is read before its mounts: a mount made in between is
        // then seen, or the store refuses the revision.
        let space = self.space_to_run(new.space).await?;
        let volume = self.stored_volume(new.volume).await?;
        if space.owner != Owner::Galaxy(volume.galaxy_id) {
            return Err(coded(
                ErrorCode::GalaxySpaceNotIn,
                format!(
                    "space `{}` is not in the galaxy of the volume `{}`, and mounts none of its \
                     volumes",
                    space.name, volume.name
                ),
            ));
        }
        if space.revision != new.revision {
            return Err(space_changed(&space));
        }
        usable(&volume)?;
        let of_space = store.mounts_of_space(space.id).await?;
        let mut all: Vec<VolumeMount> = of_space
            .iter()
            .filter(|(row, _)| row.volume_id != volume.id)
            .map(|(row, _)| VolumeMount {
                volume_id: row.volume_id,
                target: row.path.clone().into(),
                read_only: row.read_only,
            })
            .collect();
        all.push(VolumeMount {
            volume_id: volume.id,
            target: new.path.clone().into(),
            read_only: new.read_only,
        });
        crate::spec_builder::check_mounts(&all, &self.inner.config, &self.inner.layout)?;
        let writes_already = of_space
            .iter()
            .any(|(row, _)| row.volume_id == volume.id && !row.read_only);
        if !new.read_only && !writes_already {
            if volume.state == VolumeState::OverQuota {
                return Err(over_quota(&volume, "mount it to write"));
            }
            if !volume.shared_writers {
                self.refuse_second_writer(&volume, &space).await?;
            }
        }
        Ok((space, volume))
    }

    /// The refusals of [`Deployer::mount`] that come before its write, and
    /// what it would warn of. What is under way in the space is looked at
    /// with the write alone.
    pub async fn check_mount(&self, new: &NewMount) -> Result<Vec<String>> {
        let (space, volume) = self.mount_asked(new).await?;
        let on = space.backend.as_deref();
        let recorded: Vec<BackendRow> = self.inner.store.backends().await?;
        let kind = recorded.iter().find(|row| Some(row.name.as_str()) == on);
        let kind = kind.map(|row| row.kind.as_str());
        if let Err(refused) = volume.refuse_backend(on, kind) {
            return Err(self.not_mounted(new, &space, &volume, refused).await);
        }
        Ok(self.mount_warnings(new, &space, &volume).await)
    }

    async fn mount_warnings(&self, new: &NewMount, space: &Space, volume: &Volume) -> Vec<String> {
        let mut warnings = Vec::new();
        if !new.read_only && (volume.shared_writers || self.may_run_several(space).await) {
            warnings.push(SEVERAL_WRITERS.to_owned());
        }
        if !new.read_only {
            warnings.extend(self.on_nfs().await);
        } else if volume.kind == WITHOUT_SEPARATION {
            warnings.push(READ_ONLY_NOT_KEPT.to_owned());
        }
        warnings
    }

    async fn mounted(&self, new: NewMount, by: By) -> Result<(Option<Change>, Vec<String>)> {
        let store = &self.inner.store;
        let (space, volume) = self.mount_asked(&new).await?;
        let now = self.now();
        let row = VolumeMountRow {
            volume_id: volume.id,
            space_id: space.id,
            created_at: now,
            updated_at: now,
            revision: 1,
            path: new.path.clone(),
            read_only: new.read_only,
        };
        // From before the write on, so that no look finds the space at rest
        // between the write and the replacement.
        let mark = self.mark_changing(space.id);
        let stored = match store.put_mount(&row, new.revision).await {
            Ok(stored) => stored,
            Err(e @ StoreError::Unavailable(_)) => {
                // It may be stored all the same, and then it is carried out.
                self.replace_units(space.id, None);
                return Err(e.into());
            }
            Err(e) => {
                self.clear_changing(space.id, mark);
                return Err(self.not_mounted(&new, &space, &volume, e).await);
            }
        };
        let warnings = self.mount_warnings(&new, &space, &volume).await;
        if stored.revision == space.revision {
            // It has this mount already.
            self.clear_changing(space.id, mark);
            return Ok((None, warnings));
        }
        let event = self.volume_event(
            "volume.mounted",
            &volume,
            Some(by),
            json!({ "space": space.name, "path": new.path, "read_only": new.read_only }),
        );
        self.inner.events.record(event.space(space.id));
        Ok((self.carry_out(&stored, by).await, warnings))
    }

    /// Refuses a new writer while another space mounts the volume to write,
    /// or something runs that began when it did.
    async fn refuse_second_writer(&self, volume: &Volume, space: &Space) -> Result<()> {
        for mount in self.inner.store.mounts_of_volume(volume.id).await? {
            if mount.space_id != space.id && !mount.read_only {
                return Err(coded(
                    ErrorCode::VolumeWriterTaken,
                    format!(
                        "space `{}` writes to the volume `{}`. Mount it read-only, or let several \
                         spaces write with `shared_writers`",
                        self.said_space(mount.space_id).await,
                        volume.name
                    ),
                ));
            }
        }
        match self.users_of(volume, true, Some(space.id)).await?.pop() {
            None => Ok(()),
            Some(used) => Err(coded(
                ErrorCode::VolumeWriterTaken,
                format!("{used}. Wait until that has ended, or mount the volume read-only"),
            )),
        }
    }

    /// Why the store did not mount a volume, for the caller.
    async fn not_mounted(
        &self,
        new: &NewMount,
        read: &Space,
        volume: &Volume,
        refused: StoreError,
    ) -> Error {
        let code = match refused {
            StoreError::Conflict => {
                return match self.space(new.space).await {
                    Ok(now) if now.revision != read.revision => space_changed(&now),
                    Ok(_) => match self.stored_volume(new.volume).await {
                        Ok(row) if row.state == VolumeState::OverQuota => {
                            over_quota(&row, "mount it to write")
                        }
                        Ok(row) => usable(&row).err().unwrap_or_else(|| changed(&row)),
                        Err(e) => e,
                    },
                    Err(e) => e,
                };
            }
            StoreError::NotFound => {
                return match self.space(new.space).await {
                    Ok(_) => no_volume(new.volume),
                    Err(e) => e,
                };
            }
            StoreError::Invalid(why) if why == VOLUME_ON_ANOTHER_BACKEND => {
                let on = read.backend.as_deref().unwrap_or_default();
                return coded(
                    ErrorCode::VolumeBackendMismatch,
                    format!(
                        "the volume `{}` is kept by {}, and space `{}` is on the backend `{on}`: \
                         {why}",
                        volume.name,
                        match &volume.backend {
                            Some(name) => format!("the backend `{name}`"),
                            None => format!("backends of the kind `{}`", volume.kind),
                        },
                        read.name
                    ),
                );
            }
            StoreError::Invalid(why) if why == VOLUME_BEFORE_A_BACKEND => {
                ErrorCode::VolumeBackendMismatch
            }
            StoreError::Invalid(_) => ErrorCode::GalaxySpaceNotIn,
            StoreError::TooMany => ErrorCode::VolumeTooMany,
            StoreError::NameTaken => ErrorCode::VolumePathInvalid,
            StoreError::InProgress => {
                return coded(
                    ErrorCode::DeployInProgress,
                    format!(
                        "a deployment, a change or a move of the backend of space `{}` is under \
                         way; mount the volume when it has ended",
                        read.name
                    ),
                );
            }
            StoreError::WriterTaken => ErrorCode::VolumeWriterTaken,
            other => return other.into(),
        };
        coded(code, refused.to_string())
    }

    /// Ends a mount, and replaces the instances of the space, as
    /// [`Deployer::mount`] does. Asked for whatever the state of the volume
    /// and while the space is deployed or changed. A run that is going keeps
    /// what it began with. `volume.not_found` when the space does not mount
    /// the volume.
    pub async fn unmount(
        &self,
        volume: VolumeId,
        space: SpaceId,
        revision: i64,
        by: impl Into<By>,
    ) -> Result<Option<Change>> {
        let (deployer, by) = (self.clone(), by.into());
        self.whole("the end of the mount", async move {
            deployer.unmounted(volume, space, revision, by).await
        })
        .await
    }

    async fn unmounted(
        &self,
        id: VolumeId,
        space: SpaceId,
        revision: i64,
        by: By,
    ) -> Result<Option<Change>> {
        let store = &self.inner.store;
        let space = self.space_to_run(space).await?;
        let volume = self.stored_volume(id).await?;
        if space.revision != revision {
            return Err(space_changed(&space));
        }
        let mark = self.mark_changing(space.id);
        let ended = store.delete_mount(id, space.id, revision, self.now()).await;
        let stored = match ended {
            Ok(stored) => stored,
            Err(e @ StoreError::Unavailable(_)) => {
                self.replace_units(space.id, None);
                return Err(e.into());
            }
            Err(e) => {
                self.clear_changing(space.id, mark);
                return Err(match e {
                    StoreError::Conflict => space_changed(&space),
                    StoreError::NotFound => match self.space(space.id).await {
                        Ok(_) => coded(
                            ErrorCode::VolumeNotFound,
                            format!(
                                "space `{}` does not mount the volume `{}`",
                                space.name, volume.name
                            ),
                        ),
                        Err(e) => e,
                    },
                    other => other.into(),
                });
            }
        };
        let event = self.volume_event(
            "volume.unmounted",
            &volume,
            Some(by),
            json!({ "space": space.name }),
        );
        self.inner.events.record(event.space(space.id));
        Ok(self.carry_out(&stored, by).await)
    }

    /// Notes that the mounts of the space change, so that its volumes count
    /// as used until its units are replaced. The number of the change.
    pub(crate) fn mark_changing(&self, space: SpaceId) -> u64 {
        let known = &self.inner.volumes;
        let number = known.changes.fetch_add(1, Ordering::SeqCst) + 1;
        locked(&known.changing).insert(space, number);
        number
    }

    /// The last change of the space's mounts that is not carried out.
    pub(crate) fn changing_mounts(&self, space: SpaceId) -> Option<u64> {
        locked(&self.inner.volumes.changing).get(&space).copied()
    }

    /// The units have what the store said after the change `number` was
    /// made; one that came later stays noted.
    pub(crate) fn clear_changing(&self, space: SpaceId, number: u64) {
        let mut changing = locked(&self.inner.volumes.changing);
        if changing.get(&space).is_some_and(|last| *last <= number) {
            changing.remove(&space);
        }
    }

    /// Replaces the instances of a space whose mounts were just stored. The
    /// change that does it, or none when nothing runs. What cannot be done
    /// now is tried again: the mounts are stored, so nothing here fails.
    async fn carry_out(&self, space: &Space, by: By) -> Option<Change> {
        if space.kind == SpaceKind::Job {
            // The next run reads the mounts.
            if let Some(number) = self.changing_mounts(space.id) {
                self.clear_changing(space.id, number);
            }
            return None;
        }
        if space.active_version_id.is_none() {
            // Nothing has run yet. A first deployment that is under way may
            // have read the mounts of before; its units are looked at when
            // it has ended.
            self.replace_units(space.id, None);
            return None;
        }
        let here = self
            .inner
            .dispatcher
            .status(space.id)
            .is_some_and(|status| status.instances.iter().any(|i| !i.state.is_terminal()));
        let runs = here
            || match self.inner.store.entries_of(space.id).await {
                Ok(entries) => entries.iter().any(|entry| entry.count > 0),
                Err(_) => true,
            };
        if runs {
            match self.begin_mount_change(space, by.user).await {
                Ok(change) => return Some(change),
                Err(e) => tracing::warn!(
                    space = %space.name,
                    code = %e.code,
                    "the change that replaces the instances was not stored; they are replaced \
                     without it: {}",
                    e.message
                ),
            }
        } else if self.give_mounts(space.id).await.is_ok() {
            // Nothing is started: the next start has the mounts.
            return None;
        }
        self.replace_units(space.id, None);
        None
    }

    /// Gives the dispatcher the spec with the mounts of now, under the
    /// space's gate.
    async fn give_mounts(&self, space: SpaceId) -> Result<()> {
        let gate = self.gate(space);
        let _held = gate.lock().await;
        let number = self.changing_mounts(space);
        if let Some(spec) = self.wanted_spec(space).await? {
            self.inner
                .dispatcher
                .set_spec(space, spec, openseat_dispatch::Gate::ReadyFirst)
                .wait()
                .await
                .map_err(openseat_dispatch::ChangeFailure::into_error)?;
        }
        if let Some(number) = number {
            self.clear_changing(space, number);
        }
        Ok(())
    }

    /// The first thing that may still use the volume, by a mount of now or
    /// of before.
    async fn first_user_of(&self, volume: &Volume) -> Result<Option<String>> {
        let mounts = self.inner.store.mounts_of_volume(volume.id).await?;
        if !mounts.is_empty() {
            let used = self.in_use(volume, &mounts, "mount", false).await;
            return Ok(Some(used.message));
        }
        Ok(self.users_of(volume, false, None).await?.pop())
    }

    /// What may still run with the volume although the store no longer says
    /// so, or with the right to write that the store no longer gives
    /// (`writing`): the units of the spaces that the store remembers with
    /// it. The space `except` is left out.
    ///
    /// Everything that starts after the end of a mount reads the store
    /// first and does not have the volume. So what counts is what began
    /// before.
    pub(crate) async fn users_of(
        &self,
        volume: &Volume,
        writing: bool,
        except: Option<SpaceId>,
    ) -> Result<Vec<String>> {
        let mut users = Vec::new();
        for former in self.inner.store.former_users(Some(volume.id)).await? {
            if Some(former.space_id) != except && (former.wrote || !writing) {
                users.extend(self.still_used(volume, &former).await?);
            }
        }
        Ok(users)
    }

    /// What of the space may still have the mount that ended, or still write
    /// by it. When nothing can be left the row is deleted.
    async fn still_used(&self, volume: &Volume, former: &FormerUser) -> Result<Option<String>> {
        let store = &self.inner.store;
        let mounts = store.mounts_of_volume(volume.id).await?;
        // A space that mounts it still counts by that. When only reading is
        // left, its instances that read are no writers. The end of the mount
        // is stored with a later number, and so a row may go before it.
        let reads = mounts.iter().any(|m| m.space_id == former.space_id);
        let used = self
            .unit_of(volume, former, reads)
            .await?
            .map(|used| format!("{used} the volume `{}`", volume.name));
        if used.is_some() || store.forget_former_user(former).await? {
            return Ok(used);
        }
        // Another node forgot it, or another mount of the space ended
        // meanwhile and was not asked about.
        let now = store.former_users(Some(volume.id)).await?;
        let again =
            |row: &&FormerUser| (row.space_id, row.wrote) == (former.space_id, former.wrote);
        match now.iter().find(again) {
            None => Ok(None),
            Some(_) => Ok(Some(format!(
                "{} gave the volume up again a moment ago, and may still use the volume `{}`",
                self.former_name(volume, former.space_id).await?,
                volume.name
            ))),
        }
    }

    /// The first unit of the space that may have the mount. With `reads` the
    /// space still mounts the volume, and only one that writes counts.
    async fn unit_of(
        &self,
        volume: &Volume,
        former: &FormerUser,
        reads: bool,
    ) -> Result<Option<String>> {
        let inner = &self.inner;
        let store = &inner.store;
        let id = former.space_id;
        let space = store.space(id).await?;
        let ours = space
            .as_ref()
            .is_some_and(|space| space.owner == Owner::Galaxy(volume.galaxy_id));
        let name = former_name(volume, space.as_ref());
        let used = |what: String| Ok(Some(format!("{what} may still use")));

        // This node. First whether it has the mounts of now: with places the
        // store refuses a start of an earlier number, and without them the
        // spec is what a start takes.
        if !inner.numbering.load(Ordering::SeqCst) && self.changing_mounts(id).is_some() {
            return Ok(Some(format!(
                "the change of the volumes of {name} is still under way, which had"
            )));
        }
        // Before what it says it runs: an adoption under way ends when all of
        // it is said.
        if inner.dispatcher.may_run_unseen(id) {
            return Ok(Some(format!(
                "this node has not taken over all instances that ran before its start, and {name} \
                 may still use"
            )));
        }
        let status = inner.dispatcher.status(id);
        let has = |mounts: &[VolumeMount]| {
            mounts
                .iter()
                .any(|m| m.volume_id == volume.id && !(reads && m.read_only))
        };
        if status.is_some_and(|status| {
            let mut live = status.instances.iter().filter(|i| !i.state.is_terminal());
            live.any(|i| i.volumes.as_deref().is_none_or(has))
        }) {
            return used(format!("instances of {name}"));
        }

        // The other nodes, by the numbers of their places. A copy to another
        // database starts the numbers again and leaves the places behind:
        // then they say nothing of before.
        let numbers = store.wanted_of(&[id]).await?;
        let copied = space.is_some() && numbers.iter().all(|(_, now)| *now < former.wanted);
        let me = self.node_id();
        let entries = store.entries_of(id).await?;
        let runs = store.list_unfinished_runs_of(id).await?;
        let deployments = store.list_unfinished_deployments().await?;
        let changes = store.list_unfinished_changes().await?;
        // Read last: whoever declares a node gone ends these rows of it after
        // that, so that a row that is missing for this is explained here.
        let members = store.members().await?;
        let member = |node: &str| members.iter().map(|(m, _)| m).find(|m| m.id.0 == node);
        let gone = |node: &str| member(node).is_some_and(|m| m.state == MemberState::Gone);
        let alone = inner.config.one_member;
        let here = |node: &str| {
            node == me || member(node).is_some_and(|m| earlier_of(member(&me), m, alone))
        };
        let place = entries.iter().find(|e| {
            let owner = e.owner.0.as_str();
            e.count > 0 && e.wanted <= former.wanted && !here(owner) && !gone(owner)
        });
        if let Some(place) = place.filter(|_| !copied) {
            let owner = place.owner.0.as_str();
            let node = member(owner).map_or(owner, |m| m.name.as_str());
            return used(format!("instances of {name} on another node, `{node}`,"));
        }

        // What began before may have read the mounts of before.
        let until = former.ended_at.saturating_add(millis(CLOCKS_APART));
        for run in runs {
            if run.state == RunState::Running && run.started_at.is_none_or(|at| at <= until) {
                return used(if ours {
                    format!("the run `{}` of {name}", run.id)
                } else {
                    format!("a run of {name}")
                });
            }
        }
        if deployments
            .iter()
            .any(|d| d.space_id == id && d.created_at <= until && !gone(&d.node_id))
        {
            return used(format!("a deployment of {name} that began before"));
        }
        let now = self.now();
        if changes.iter().any(|c| {
            c.space_id == id
                && c.created_at <= until
                && c.updated_at > now.saturating_sub(CHANGE_RUNS_AT_MOST_MS)
        }) {
            return used(format!("a change of {name} that began before"));
        }

        // What nobody can tell counts for its time.
        let minutes = |until: Millis| until.saturating_sub(now).div_euclid(60_000) + 1;
        let kept = former.ended_at.saturating_add(millis(FORMER_KEPT));
        if (space.is_none() || copied) && kept > now {
            return Ok(Some(format!(
                "{name} counts as in use for {} more minutes, since another node may still run it \
                 with",
                minutes(kept)
            )));
        }
        if let Some((member, why, until)) = may_run_on(&members, &me, alone, now) {
            let node = &member.name;
            return Ok(Some(match until {
                Some(until) => format!(
                    "the node `{node}` {why}, and counts for {} more minutes as one that may \
                     still run {name} with",
                    minutes(until)
                ),
                None => format!("the node `{node}` {why}; it may still run {name} with"),
            }));
        }
        Ok(None)
    }

    async fn former_name(&self, volume: &Volume, space: SpaceId) -> Result<String> {
        let space = self.inner.store.space(space).await?;
        Ok(former_name(volume, space.as_ref()))
    }

    /// Whether a run of the space is going that may have a volume of the
    /// galaxy that the space is to leave.
    pub(crate) async fn run_with_a_volume(&self, space: &Space) -> Result<Option<Run>> {
        let store = &self.inner.store;
        if !matches!(space.owner, Owner::Galaxy(_)) {
            return Ok(None);
        }
        let mounts = store.mounts_of_space(space.id).await?;
        let mut former = store.former_users(None).await?;
        former.retain(|row| row.space_id == space.id);
        if mounts.is_empty() && former.is_empty() {
            return Ok(None);
        }
        for run in store.list_unfinished_runs_of(space.id).await? {
            let before = |ended: Millis| {
                let until = ended.saturating_add(millis(CLOCKS_APART));
                run.started_at.is_none_or(|at| at <= until)
            };
            if run.state == RunState::Running
                && (!mounts.is_empty() || former.iter().any(|row| before(row.ended_at)))
            {
                return Ok(Some(run));
            }
        }
        Ok(None)
    }

    /// After a move that ended the mounts of a space: says so, and ends the
    /// runs that began with them since the move was looked at.
    pub(crate) async fn mounts_ended(
        &self,
        space: &Space,
        ended: &[VolumeId],
        by: UserId,
        client: Option<IpAddr>,
    ) {
        let store = &self.inner.store;
        for id in ended {
            if let Ok(Some(volume)) = store.volume(*id).await {
                let by = Some(By { user: by, client });
                let detail = json!({ "space": space.name });
                let event = self.volume_event("volume.unmounted", &volume, by, detail);
                self.inner.events.record(event.space(space.id));
            }
        }
        let runs = match store.list_unfinished_runs_of(space.id).await {
            Ok(runs) => runs,
            Err(e) => {
                tracing::warn!(space = %space.name, "its runs were not looked at: {e}");
                return;
            }
        };
        for run in runs.iter().filter(|run| run.state == RunState::Running) {
            if let Err(e) = self.cancel_run(run.id, Some(by)).await {
                tracing::warn!(
                    run = %run.id,
                    "a run with a volume of the former galaxy was not ended: {}",
                    e.message
                );
            }
        }
    }

    /// Whether what this node has of the space uses volumes.
    pub(crate) fn has_volumes_here(&self, space: SpaceId) -> bool {
        self.inner.dispatcher.status(space).is_some_and(|status| {
            !status.volumes.is_empty()
                || status.instances.iter().any(|i| {
                    !i.state.is_terminal()
                        && i.volumes
                            .as_ref()
                            .is_some_and(|volumes| !volumes.is_empty())
                })
        })
    }

    /// Whether instances of this node that are each of one user have other
    /// volumes than `spec` says. Such an instance goes on for as long as its
    /// user's session, so it is not waited for.
    pub(crate) async fn users_have_other_volumes(
        &self,
        space: SpaceId,
        spec: &openseat_dispatch::WantedSpec,
    ) -> Result<bool> {
        if spec.settings.identity != Identity::Start {
            return Ok(false);
        }
        let Some(status) = self.inner.dispatcher.status(space) else {
            return Ok(false);
        };
        let wanted = &spec.template.volumes();
        let mut unknown = false;
        for instance in status.instances.iter().filter(|i| !i.state.is_terminal()) {
            match &instance.volumes {
                Some(volumes) if volumes != wanted => return Ok(true),
                Some(_) => {}
                None => unknown = true,
            }
        }
        Ok(unknown && {
            let former = self.inner.store.former_users(None).await?;
            former.iter().any(|row| row.space_id == space)
        })
    }

    /// Looks after the volumes every [`LOOK_EVERY`], until the dispatcher
    /// ends. The Hub calls it once at its start.
    pub fn start_volumes(&self) {
        let deployer = self.clone();
        tokio::spawn(async move {
            loop {
                deployer.inner.clock.sleep(LOOK_EVERY).await;
                if deployer.inner.dispatcher.is_shut_down() {
                    return;
                }
                let report = deployer.tick_volumes().await;
                for error in &report.errors {
                    tracing::warn!("looking after the volumes: {error}");
                }
            }
        });
    }

    /// One look after the volumes, on the node that gets the lease
    /// [`LEASE`]: removes what is due, ends creations that nobody goes on
    /// with, sets the hard quotas a crash left unset, and measures the
    /// volumes with a measured quota that were not measured for
    /// `galaxies.volume_scan_interval`.
    pub async fn tick_volumes(&self) -> VolumesReport {
        let inner = &self.inner;
        let mut report = VolumesReport::default();
        if self.is_draining() {
            return report;
        }
        let holder = NodeId(self.node_id());
        let sent = clock_ms();
        let lease = match inner.store.hold_lease(LEASE, &holder, LEASE_TTL).await {
            Ok(openseat_store::model::Leased::Held(lease)) => lease,
            Ok(_) => return report,
            Err(e) => {
                report.errors.push(format!("the lease `{LEASE}`: {e}"));
                return report;
            }
        };
        report.lease_held = true;
        let renewed = Renewed::start(
            std::sync::Arc::clone(&inner.store),
            LEASE,
            lease.clone(),
            sent,
        );
        openseat_store::under_lease(&lease, self.look_after(&renewed, &lease, &mut report)).await;
        drop(renewed);
        if let Err(e) = inner.store.drop_lease(&lease).await {
            tracing::debug!("the lease `{LEASE}` was not given up: {e}");
        }
        report
    }

    /// Asks of each former mount whether anything can be left of it, so that
    /// its row does not wait for somebody who asks. One that cannot be asked
    /// about keeps no other one waiting.
    async fn settle_former_users(&self, renewed: &Renewed, report: &mut VolumesReport) {
        let store = &self.inner.store;
        let all = match store.former_users(None).await {
            Ok(all) => all,
            Err(e) => {
                report.errors.push(format!("the former mounts: {e}"));
                return;
            }
        };
        for former in all {
            if !renewed.alive() {
                return;
            }
            let asked = async {
                if let Some(volume) = store.volume(former.volume_id).await? {
                    self.still_used(&volume, &former).await?;
                }
                Ok::<_, Error>(())
            };
            if let Err(e) = asked.await {
                report.errors.push(format!(
                    "a former mount of the volume {}: {}",
                    former.volume_id, e.message
                ));
            }
        }
    }

    /// The volume a look comes to next, and marks it as `looked` at: first
    /// what is due to be removed or given up, which is read again each time,
    /// then the volumes in use. In each the ones that kept a look waiting
    /// come last, and the ones measured longest ago first.
    async fn next_to_look_at(&self, looked: &mut HashSet<VolumeId>) -> Result<Option<Volume>> {
        let store = &self.inner.store;
        let now = self.now();
        let slow = locked(&self.inner.volumes.slow).clone();
        let states = [
            &[
                VolumeState::Creating,
                VolumeState::Removing,
                VolumeState::Deleting,
            ][..],
            &[VolumeState::Ready, VolumeState::OverQuota],
        ];
        for states in states {
            let mut volumes = store.volumes_in(states).await?;
            volumes.retain(|volume| {
                // One that is held may become due before the look ends.
                let due = volume.state != VolumeState::Deleting
                    || volume.delete_after.is_some_and(|until| until <= now);
                due && !looked.contains(&volume.id)
            });
            volumes.sort_by_key(|volume| (slow.contains(&volume.id), volume.measured_at));
            if let Some(next) = volumes.into_iter().next() {
                looked.insert(next.id);
                return Ok(Some(next));
            }
        }
        Ok(None)
    }

    async fn look_after(&self, renewed: &Renewed, lease: &LeaseHeld, report: &mut VolumesReport) {
        self.settle_former_users(renewed, report).await;
        let ends = self.now().saturating_add(millis(LOOK_LIMIT));
        let mut looked = HashSet::new();
        // The removals that gave way, until another volume was looked at.
        let mut gave_way: Vec<VolumeId> = Vec::new();
        let mut hanging = 0;
        while self.now() < ends && hanging < HANGING_AT_MOST {
            if !renewed.alive() {
                report.stopped = true;
                return;
            }
            let volume = match self.next_to_look_at(&mut looked).await {
                Ok(Some(volume)) => volume,
                Ok(None) => return,
                Err(e) => {
                    report.errors.push(format!("the volumes: {}", e.message));
                    return;
                }
            };
            let looked_at = self
                .look_for_a_while(&volume, lease, report, &mut hanging)
                .await;
            if locked(&self.inner.volumes.busy).remove(&volume.id) {
                gave_way.push(volume.id);
            } else {
                for id in gave_way.drain(..) {
                    looked.remove(&id);
                }
            }
            if let Err(e) = looked_at {
                if matches!(volume.state, VolumeState::Deleting | VolumeState::Removing) {
                    self.say_late(&volume, e.code, &e.message);
                }
                report.errors.push(format!(
                    "volume `{}` ({}): {}",
                    volume.name, volume.id, e.message
                ));
            }
        }
    }

    /// [`Deployer::look_at`] in a task of its own, for at most
    /// [`VOLUME_LIMIT`], or [`REMOVAL_LIMIT`]: a backend that does not answer keeps no other
    /// volume waiting. The task goes on, and until it ends no look works on
    /// the volume again.
    async fn look_for_a_while(
        &self,
        volume: &Volume,
        lease: &LeaseHeld,
        report: &mut VolumesReport,
        hanging: &mut usize,
    ) -> Result<()> {
        let hangs = || {
            internal(
                "the backend does not answer a call on the volume; it is waited for, and none is \
                 made beside it",
            )
        };
        if !locked(&self.inner.volumes.looking).insert(volume.id) {
            return Err(hangs());
        }
        let looking = Looking(self.clone(), volume.id);
        let limit = match volume.state {
            VolumeState::Ready | VolumeState::OverQuota => VOLUME_LIMIT,
            _ => REMOVAL_LIMIT,
        };
        let (id, volume, lease) = (volume.id, volume.clone(), lease.clone());
        let mut working = tokio::spawn(async move {
            let deployer = &looking.0;
            let mut did = VolumesReport::default();
            let done = match volume.state {
                // What a measure or a quota writes is decided by the row,
                // as it is without a look: it may end after the lease.
                VolumeState::Ready | VolumeState::OverQuota => {
                    deployer.look_at(&volume, &mut did).await
                }
                _ => {
                    let look = deployer.look_at(&volume, &mut did);
                    openseat_store::under_lease(&lease, look).await
                }
            };
            (done, did)
        });
        tokio::select! {
            ended = &mut working => {
                locked(&self.inner.volumes.slow).remove(&id);
                let (done, did) = ended.map_err(|e| internal(format!("the look stopped: {e}")))?;
                report.measured += did.measured;
                report.abandoned += did.abandoned;
                report.removed += did.removed;
                for why in did.waiting {
                    if !report.waiting.contains(&why) {
                        report.waiting.push(why);
                    }
                }
                done
            }
            () = self.inner.clock.sleep(limit) => {
                locked(&self.inner.volumes.slow).insert(id);
                *hanging += 1;
                Err(hangs())
            }
        }
    }

    async fn look_at(&self, volume: &Volume, report: &mut VolumesReport) -> Result<()> {
        let (inner, now) = (&self.inner, self.now());
        let past = |since: Millis, wait: Duration| since.saturating_add(millis(wait)) <= now;
        let removing = match volume.state {
            VolumeState::Creating => {
                if locked(&inner.volumes.making).contains(&volume.id)
                    || !past(volume.created_at, CREATION_LEFT)
                {
                    return Ok(());
                }
                let why = internal("the node that made the volume stopped before it was ready");
                report.abandoned += 1;
                let (left, given_up) = self.abandon(volume.id, &why).await;
                if given_up {
                    self.say_create_failed(volume, None, &why);
                }
                let gone = match &left {
                    Left::Removing(volume) => self.is_removed(volume).await,
                    Left::LateTree(id) => self.remove_late_tree(*id, &why).await,
                    Left::Unknown => false,
                };
                report.removed += u64::from(gone);
                return Ok(());
            }
            VolumeState::Deleting => {
                if volume.delete_after.is_none_or(|until| until > now) {
                    return Ok(());
                }
                if let Some(used) = self.first_user_of(volume).await? {
                    self.kept_for_now(volume, used, report);
                    return Ok(());
                }
                let step = inner
                    .store
                    .step_volume(volume.id, VolumeState::Deleting, VolumeStep::Remove, now)
                    .await;
                match step {
                    Ok(removing) => removing,
                    // Restored, or another node was first.
                    Err(StoreError::Conflict | StoreError::NotFound) => return Ok(()),
                    Err(e) => return Err(e.into()),
                }
            }
            VolumeState::Removing => volume.clone(),
            VolumeState::Ready | VolumeState::OverQuota => {
                if volume.method == QuotaMethod::Hard {
                    if !self.quota_is_set(volume) {
                        self.set_quota(volume.id).await?;
                    }
                } else if volume
                    .measured_at
                    .is_none_or(|at| past(at, inner.config.volumes.scan_interval))
                {
                    match self.measured(volume.id).await {
                        Ok(_) => report.measured += 1,
                        Err(e) if is_busy(&e) => {}
                        Err(e) => return Err(e),
                    }
                }
                return Ok(());
            }
            VolumeState::Unknown => return Ok(()),
        };
        // A creation that this process is giving up is its own to remove.
        if locked(&inner.volumes.making).contains(&volume.id) {
            return Ok(());
        }
        match self.remove_tree_of(&removing).await? {
            None => report.removed += 1,
            Some(why) => self.kept_for_now(volume, why, report),
        }
        Ok(())
    }

    /// Says once that a volume that is due to be removed is kept.
    fn kept_for_now(&self, volume: &Volume, why: String, report: &mut VolumesReport) {
        if locked(&self.inner.volumes.said).insert(volume.id) {
            tracing::info!(volume = %volume.id, "the volume is due to be removed and waits: {why}");
        }
        self.say_late(volume, ErrorCode::VolumeInUse, &why);
        report.waiting.push(why);
    }

    /// Says once, in an event, that a removal waits or fails for longer than
    /// [`REMOVAL_LATE`], and in the log what to do. The event has the id
    /// that every process gives it, so that the store keeps one.
    fn say_late(&self, volume: &Volume, code: ErrorCode, why: &str) {
        let since = volume.delete_after.unwrap_or(volume.updated_at);
        let due = since.saturating_add(millis(REMOVAL_LATE));
        if due > self.now() || !locked(&self.inner.volumes.late).insert((volume.id, due)) {
            return;
        }
        tracing::warn!(
            volume = %volume.id,
            code = %code,
            "the volume `{}` was to be removed more than a day ago, and is kept: {why}. When \
             something uses it, end what is named; stop a node that was cut off before it is \
             given up. When its backend fails, look at the log of the backend and at the \
             directory of the volume. The removal is tried again every minute",
            volume.name
        );
        let detail = json!({ "since": since, "message": why });
        let mut event = self
            .volume_event("volume.removal_delayed", volume, None, detail)
            .reason(code);
        event.id = late_event_id(volume.id, due);
        self.inner.events.record(event);
    }
}

/// The space that had the volume, as the volume's galaxy may read it: its name
/// is for the members of its own galaxy only.
fn former_name(volume: &Volume, space: Option<&Space>) -> String {
    match space {
        Some(space) if space.owner == Owner::Galaxy(volume.galaxy_id) => {
            format!("space `{}`", space.name)
        }
        Some(_) => "a space that left the galaxy".to_owned(),
        None => "a space that was deleted".to_owned(),
    }
}

/// The id of the event that the volume was due to be removed at `due` and is
/// still there: a UUIDv7 of that time, with the random part of the volume's.
fn late_event_id(volume: VolumeId, due: Millis) -> EventId {
    const BELOW_THE_TIME: u128 = (1 << 80) - 1;
    let time = u128::from(due.unsigned_abs()) << 80;
    let bits = time | (volume.as_uuid().as_u128() & BELOW_THE_TIME);
    EventId::from_uuid(uuid::Uuid::from_u128(bits))
}

fn space_changed(space: &Space) -> Error {
    coded(
        ErrorCode::ConflictRevision,
        format!("space `{}` changed meanwhile; look at it again", space.name),
    )
}
