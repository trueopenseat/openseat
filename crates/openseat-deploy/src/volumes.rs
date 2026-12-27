//! Volumes of galaxies (galaxies, §5): made, resized, deleted, restored,
//! mounted, measured, and looked after.
//!
//! Every act takes its step in the store first and touches the tree after
//! it, so that a crash leaves a row that says what is still to be done. The
//! look [`Deployer::tick_volumes`] does it, on whichever node has the lease.
//!
//! A tree is removed only when the hold is over and nothing uses it. The
//! store refuses to delete a volume that a space mounts; what still runs
//! with a mount that has ended is found by [`Deployer::users_of`], and where
//! that cannot be told, the volume counts as used.

use crate::retention::{LEASE_TTL, Renewed, clock_ms};
use crate::util::{internal, io_error};
use crate::{Deployer, locked};
use openseat_store::model::{
    BackendRow, Change, Millis, NodeId, Owner, Run, Space, SpaceKind, VOLUME_BEFORE_A_BACKEND,
    VOLUME_ON_ANOTHER_BACKEND, Volume, VolumeMountRow, VolumeStep,
};
use openseat_store::repo::{Store, StoreError};
use openseat_types::api::galaxies::{QuotaMethod, VolumeState};
use openseat_types::api::runs::RunState;
use openseat_types::config::BackendKind;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::event::Event;
use openseat_types::galaxies::VolumeName;
use openseat_types::id::{GalaxyId, SpaceId, UserId, VolumeId};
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

/// How far the clocks of two nodes may differ where the time that one wrote
/// is compared with the time that the other wrote.
const CLOCKS_APART: Duration = Duration::from_secs(60);

/// How often a quota is set again because another one was stored meanwhile.
const QUOTA_TRIES: usize = 8;

/// The kind of which each backend keeps volumes of its own, with groups of
/// its own; a volume of another kind is one of the host (GX-65).
const KEPT_BY_ONE_BACKEND: &str = "podman";

/// The kind that shows a program every file as its own user sees it.
const WITHOUT_SEPARATION: &str = "process";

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
    quotas: Mutex<HashMap<VolumeId, i64>>,
    /// The spaces whose mounts changed and whose units this node has not
    /// yet replaced, each with the number of its last change.
    changing: Mutex<HashMap<SpaceId, u64>>,
    changes: AtomicU64,
    /// The volumes that wait to be removed and of which the log has it.
    said: Mutex<HashSet<VolumeId>>,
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
/// here or stopped.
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
    )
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

/// Refuses a volume that spaces cannot use, by its state.
fn usable(volume: &Volume) -> Result<()> {
    let (code, why) = match volume.state {
        VolumeState::Ready | VolumeState::OverQuota => return Ok(()),
        VolumeState::Creating => (
            ErrorCode::DeployInProgress,
            "is still being made; try again when it is ready",
        ),
        VolumeState::Deleting => (
            ErrorCode::VolumeNotFound,
            "is deleted; restore it first, while it can be",
        ),
        VolumeState::Removing => (ErrorCode::VolumeNotFound, "is being removed"),
        VolumeState::Unknown => (
            ErrorCode::VolumeUnsupported,
            "is in a state this release does not know; use a node of the newer release",
        ),
    };
    Err(coded(code, format!("the volume `{}` {why}", volume.name)))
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
/// when it is made, and whether it is NFS.
async fn file_system_of(dir: &Path) -> Result<(u64, bool)> {
    const NFS: i64 = 0x6969;
    let dir = dir.to_path_buf();
    openseat_types::shared::files::call(move || {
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
    .map_err(|e| {
        io_error(
            "the size of the file system of the volumes cannot be read",
            &e,
        )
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
        let because = || support.reason.clone().unwrap_or_default();
        if !support.volumes {
            return Err(coded(ErrorCode::VolumeUnsupported, because()));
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
        let (room, _) = file_system_of(&inner.config.volumes.dir).await?;
        let no_hard_quota = |why: String| {
            coded(
                ErrorCode::VolumeQuotaUnavailable,
                format!(
                    "the backend `{name}` cannot keep a quota: {why}. An administrator can allow \
                     quotas that are only measured with `storage.measured_quotas = true`"
                ),
            )
        };
        let measured = inner.config.volumes.measured_quotas;
        let mut method = if support.hard_quota {
            QuotaMethod::Hard
        } else if measured {
            QuotaMethod::Measured
        } else {
            return Err(no_hard_quota(because()));
        };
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
            let gone = self.abandon(id, Some(by), &failed).await;
            let only_the_quota = failed.code == ErrorCode::VolumeQuotaUnavailable;
            if !(only_the_quota && method == QuotaMethod::Hard) {
                return Err(failed);
            }
            if !measured {
                return Err(no_hard_quota(failed.message));
            }
            if !gone {
                return Err(failed);
            }
            method = QuotaMethod::Measured;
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
            made = inner.backends.create_volume(backend, id, quota, hard, group) => made?,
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

    /// Gives up a creation: the row says so first, and only then is the
    /// tree removed. A volume that became `ready` all the same is left as it
    /// is. Whether nothing is left of it; what is, the next look removes.
    async fn abandon(&self, id: VolumeId, by: Option<By>, why: &Error) -> bool {
        let store = &self.inner.store;
        let step = store
            .step_volume(id, VolumeState::Creating, VolumeStep::Abandoned, self.now())
            .await;
        let removing = match step {
            Ok(volume) => {
                let event = self
                    .volume_event(
                        "volume.create_failed",
                        &volume,
                        by,
                        json!({ "message": why.message }),
                    )
                    .reason(why.code);
                self.inner.events.record(event);
                volume
            }
            Err(StoreError::Conflict | StoreError::NotFound | StoreError::Unavailable(_)) => {
                match store.volume(id).await {
                    // Another node gave it up. The tree may have been made
                    // after that node looked for it.
                    Ok(Some(row)) if row.state == VolumeState::Removing => row,
                    Ok(None) => return self.remove_late_tree(id, why).await,
                    _ => return false,
                }
            }
            Err(e) => {
                tracing::warn!(volume = %id, "a creation could not be given up: {e}");
                return false;
            }
        };
        match self.remove_tree_of(&removing).await {
            Ok(gone) => gone.is_none(),
            Err(e) => {
                tracing::warn!(
                    volume = %id,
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
            Err(e) if is_busy(&e) => return Ok(Some(e.message)),
            Err(e) => return Err(e),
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
        usable(&before)?;
        let quota = change.quota.map(quota_of).transpose()?;
        let quota = quota.filter(|quota| *quota != before.quota_bytes);
        if quota.is_some_and(|quota| quota < before.quota_bytes)
            && before.state == VolumeState::OverQuota
        {
            return Err(over_quota(&before, "lower the quota"));
        }
        let shared = change
            .shared_writers
            .filter(|on| *on != before.shared_writers);
        if shared == Some(false) {
            let mounts = store.mounts_of_volume(id).await?;
            let mut writers: Vec<_> = mounts.iter().filter(|m| !m.read_only).collect();
            if let [one] = writers[..]
                && let Some(used) = self
                    .users_of(&before, true, Some(one.space_id))
                    .await?
                    .pop()
            {
                return Err(coded(ErrorCode::VolumeInUse, used));
            }
            if writers.len() > 1 {
                writers.sort_by_key(|m| m.space_id);
                return Err(self.in_use(&before, &mounts, "write to", true).await);
            }
        }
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
                    let mut e = self.not_changed(id, e).await;
                    if quota.is_some() {
                        self.after_resize(&now, &before, by).await;
                        e.message =
                            format!("the quota is changed, and not the writers: {}", e.message);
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
            warnings.push(SEVERAL_WRITERS.to_owned());
            warnings.extend(self.on_nfs().await);
        }
        // What the measure made of it.
        let now = store.volume(id).await?.unwrap_or(now);
        Ok((now, warnings))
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
            locked(&self.inner.volumes.quotas).insert(volume.id, volume.quota_bytes);
        }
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
                .await?;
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

    /// Deletes a volume that no space mounts. Its data stays for
    /// `galaxies.volume_hold`, and the volume can be restored for as long.
    pub async fn delete_volume(
        &self,
        id: VolumeId,
        revision: i64,
        by: impl Into<By>,
    ) -> Result<Volume> {
        let store = &self.inner.store;
        let by = by.into();
        let before = self.stored_volume(id).await?;
        if before.revision != revision {
            return Err(changed(&before));
        }
        usable(&before)?;
        let mounts = store.mounts_of_volume(id).await?;
        if !mounts.is_empty() {
            return Err(self.in_use(&before, &mounts, "mount", false).await);
        }
        let now = self.now();
        let until = now.saturating_add(millis(self.inner.config.volumes.hold));
        match store.delete_volume(id, revision, until, now).await {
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

    /// Restores a deleted volume before its hold is over, and measures it.
    pub async fn restore_volume(
        &self,
        id: VolumeId,
        revision: i64,
        by: impl Into<By>,
    ) -> Result<Volume> {
        let store = &self.inner.store;
        let by = by.into();
        let before = self.stored_volume(id).await?;
        if before.revision != revision {
            return Err(changed(&before));
        }
        let now = self.now();
        if before.state != VolumeState::Deleting || before.delete_after.is_none_or(|at| at <= now) {
            return Err(match before.state {
                VolumeState::Ready | VolumeState::OverQuota => coded(
                    ErrorCode::ConflictRevision,
                    format!("the volume `{}` is not deleted", before.name),
                ),
                VolumeState::Deleting => coded(
                    ErrorCode::VolumeNotFound,
                    format!(
                        "the volume `{}` can no longer be restored: its time is over",
                        before.name
                    ),
                ),
                _ => usable(&before).err().unwrap_or_else(|| changed(&before)),
            });
        }
        match store.restore_volume(id, revision, now).await {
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
    /// being measured or changed: nothing is stored then.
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
        let volume = self.stored_volume(id).await?;
        usable(&volume)?;
        let name = self.backend_of_volume(&volume).await?;
        let found = self.inner.backends.measure_volume(&name, id).await;
        if found.as_ref().is_err_and(nobody_looked) {
            return found;
        }
        let step = VolumeStep::Measured {
            used_bytes: found.as_ref().ok().map(|holds| holds.bytes),
            unshared_files: found.as_ref().ok().map(|holds| holds.unshared),
        };
        let store = &self.inner.store;
        let stored = store.step_volume(id, volume.state, step, self.now()).await;
        match stored {
            Ok(after) if after.state != volume.state => {
                if after.state == VolumeState::OverQuota {
                    let mut detail =
                        json!({ "quota": after.quota_bytes, "used": after.used_bytes });
                    if let Err(e) = &found {
                        detail["message"] = json!(e.message);
                    }
                    self.say("volume.over_quota", &after, None, detail);
                } else {
                    tracing::info!(volume = %id, "the volume is within its quota again");
                }
            }
            // Its state changed meanwhile: what was found is of before.
            Ok(_) | Err(StoreError::Conflict | StoreError::NotFound) => {}
            Err(e) => return Err(e.into()),
        }
        found
    }

    /// Measures a volume after a change of it, for a while, and then without
    /// the caller. A measure that fails is made again by the next look.
    async fn measure_after(&self, id: VolumeId) {
        let deployer = self.clone();
        let measuring = tokio::spawn(async move {
            if let Err(e) = deployer.measured(id).await {
                tracing::info!(volume = %id, code = %e.code, "not measured: {}", e.message);
            }
        });
        tokio::select! {
            _ = measuring => {}
            () = self.inner.clock.sleep(MEASURE_WAIT) => {}
        }
    }

    /// The volumes a unit of the space mounts, as they are stored now. A
    /// volume that spaces cannot use is refused: the unit does not start.
    pub(crate) async fn mounts_of(&self, space: SpaceId) -> Result<Vec<(VolumeName, VolumeMount)>> {
        let mut mounts = Vec::new();
        for (mount, volume) in self.inner.store.mounts_of_space(space).await? {
            usable(&volume)?;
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

    async fn mounted(&self, new: NewMount, by: By) -> Result<(Option<Change>, Vec<String>)> {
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
        let mut warnings = Vec::new();
        if !new.read_only && (volume.shared_writers || self.may_run_several(&space).await) {
            warnings.push(SEVERAL_WRITERS.to_owned());
        }
        if !new.read_only {
            warnings.extend(self.on_nfs().await);
        } else if volume.kind == WITHOUT_SEPARATION {
            warnings.push(READ_ONLY_NOT_KEPT.to_owned());
        }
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
    /// (`writing`): instances here, instances of other nodes, and runs. The
    /// space `except` is left out.
    ///
    /// Everything that starts after the end of a mount reads the store
    /// first and does not have the volume. So what counts is what began
    /// before, and where that cannot be told, it counts.
    pub(crate) async fn users_of(
        &self,
        volume: &Volume,
        writing: bool,
        except: Option<SpaceId>,
    ) -> Result<Vec<String>> {
        let inner = &self.inner;
        let store = &inner.store;
        let has = |mounts: &[VolumeMount]| {
            mounts
                .iter()
                .any(|m| m.volume_id == volume.id && !(writing && m.read_only))
        };
        // Nothing that began before the volume was made has it.
        let apart = millis(CLOCKS_APART);
        let made_before = |began: Millis| began.saturating_add(apart) < volume.created_at;
        let name = &volume.name;
        let mut users = Vec::new();

        for space in inner.dispatcher.spaces() {
            if Some(space) == except {
                continue;
            }
            let Some(status) = inner.dispatcher.status(space) else {
                continue;
            };
            let runs = status
                .instances
                .iter()
                .filter(|i| !i.state.is_terminal() && !made_before(i.started_at))
                .any(|i| i.volumes.as_deref().is_none_or(has));
            if runs || has(&status.volumes) {
                let space = self.said_space(space).await;
                users.push(format!(
                    "instances of space `{space}` may still use the volume `{name}`"
                ));
            }
        }
        // A deployment or a change that read the mounts of before has not
        // started its instance yet.
        let changing: Vec<_> = locked(&inner.volumes.changing).keys().copied().collect();
        for space in changing {
            if Some(space) != except {
                let space = self.said_space(space).await;
                users.push(format!(
                    "the change of the volumes of space `{space}` is still under way"
                ));
            }
        }
        if inner.numbering.load(Ordering::SeqCst) {
            users.extend(self.users_elsewhere(volume, writing, except).await?);
        }
        // A deployment or a change of another node, which read the mounts of
        // before and has not started its instance yet.
        let deployments = store.list_unfinished_deployments().await?;
        let changes = store.list_unfinished_changes().await?;
        let began = deployments
            .iter()
            .map(|d| (d.space_id, d.created_at))
            .chain(changes.iter().map(|c| (c.space_id, c.created_at)));
        for (id, began) in began {
            if Some(id) == except {
                continue;
            }
            let Some(space) = store.space(id).await? else {
                continue;
            };
            if space.owner == Owner::Galaxy(volume.galaxy_id)
                && space.updated_at.saturating_add(apart) >= began
            {
                users.push(format!(
                    "a deployment or a change of space `{}` began before its volumes changed, and \
                     may start with the volume `{name}`",
                    space.name
                ));
            }
        }
        let mounts = store.mounts_of_volume(volume.id).await?;
        for run in store.list_unfinished_runs().await? {
            if Some(run.space_id) != except
                && run.state == RunState::Running
                && !run.started_at.is_some_and(made_before)
                && self
                    .run_may_have(&run, writing.then_some(volume.galaxy_id), &mounts)
                    .await?
            {
                let space = self.said_space(run.space_id).await;
                users.push(format!(
                    "the run `{}` of space `{space}` may still use the volume `{name}`",
                    run.id
                ));
            }
        }
        Ok(users)
    }

    /// The spaces of which another node has instances of an earlier number:
    /// a change of the mounts raises the number, so these may have the
    /// mounts of before. Those of this node are known one by one.
    async fn users_elsewhere(
        &self,
        volume: &Volume,
        writing: bool,
        except: Option<SpaceId>,
    ) -> Result<Vec<String>> {
        let store = &self.inner.store;
        let me = self.node_id();
        let mut entries = store.entries_all().await?;
        entries.retain(|e| e.count > 0 && e.owner.0 != me && Some(e.space) != except);
        let mut spaces: Vec<_> = entries.iter().map(|e| e.space).collect();
        spaces.dedup();
        if spaces.is_empty() {
            return Ok(Vec::new());
        }
        let numbers: HashMap<_, _> = store.wanted_of(&spaces).await?.into_iter().collect();
        let mut users = Vec::new();
        for space in spaces {
            let now = numbers.get(&space);
            if entries
                .iter()
                .all(|e| e.space != space || Some(&e.wanted) == now)
            {
                continue;
            }
            // A second writer matters among the spaces of the galaxy: one
            // that left it has its instances stopped at once.
            let there = store.space(space).await?;
            let other = there
                .as_ref()
                .is_some_and(|s| s.owner != Owner::Galaxy(volume.galaxy_id));
            if writing && other {
                continue;
            }
            let space = there.map_or_else(|| space.to_string(), |s| s.name.to_string());
            users.push(format!(
                "instances of space `{space}` on another node may still use the volume `{}`",
                volume.name
            ));
        }
        Ok(users)
    }

    /// Whether a run that is going may have the volume, or, for a galaxy,
    /// whether it may write to it beside another space of that galaxy. It has the mounts
    /// its space had when it started. Those are the ones of now, unless the
    /// space changed since: every change of its mounts is one of the space.
    async fn run_may_have(
        &self,
        run: &Run,
        writing_in: Option<GalaxyId>,
        mounts: &[VolumeMountRow],
    ) -> Result<bool> {
        let now = mounts.iter().find(|m| m.space_id == run.space_id);
        if now.is_some_and(|mount| !(writing_in.is_some() && mount.read_only)) {
            return Ok(true);
        }
        let Some(started) = run.started_at else {
            return Ok(true);
        };
        let Some(space) = self.inner.store.space(run.space_id).await? else {
            return Ok(true);
        };
        // A second writer matters among the spaces of the galaxy.
        if writing_in.is_some_and(|galaxy| space.owner != Owner::Galaxy(galaxy)) {
            return Ok(false);
        }
        Ok(space.updated_at.saturating_add(millis(CLOCKS_APART)) >= started)
    }

    /// Whether a run of the space is going that may have a volume of the
    /// galaxy that the space is to leave.
    pub(crate) async fn run_with_a_volume(&self, space: &Space) -> Result<Option<Run>> {
        let store = &self.inner.store;
        let Owner::Galaxy(galaxy) = space.owner else {
            return Ok(None);
        };
        let volumes = store.volumes_of(galaxy).await?;
        let mut mounts = Vec::new();
        for volume in &volumes {
            mounts.extend(store.mounts_of_volume(volume.id).await?);
        }
        if volumes.is_empty() {
            return Ok(None);
        }
        for run in store.list_unfinished_runs_of(space.id).await? {
            if run.state == RunState::Running && self.run_may_have(&run, None, &mounts).await? {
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
        openseat_store::under_lease(&lease, self.look_after(&renewed, &mut report)).await;
        drop(renewed);
        if let Err(e) = inner.store.drop_lease(&lease).await {
            tracing::debug!("the lease `{LEASE}` was not given up: {e}");
        }
        report
    }

    async fn look_after(&self, renewed: &Renewed, report: &mut VolumesReport) {
        let store = &self.inner.store;
        let due = [
            VolumeState::Creating,
            VolumeState::Removing,
            VolumeState::Deleting,
        ];
        let used = [VolumeState::Ready, VolumeState::OverQuota];
        // Removals before measures, which may take long.
        for states in [&due[..], &used[..]] {
            let volumes = match store.volumes_in(states).await {
                Ok(volumes) => volumes,
                Err(e) => {
                    report.errors.push(format!("the volumes: {e}"));
                    return;
                }
            };
            for volume in volumes {
                if !renewed.alive() {
                    report.stopped = true;
                    return;
                }
                if let Err(e) = self.look_at(&volume, report).await {
                    report.errors.push(format!(
                        "volume `{}` ({}): {}",
                        volume.name, volume.id, e.message
                    ));
                }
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
                report.removed += u64::from(self.abandon(volume.id, None, &why).await);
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
                    let set = locked(&inner.volumes.quotas).get(&volume.id).copied();
                    if set != Some(volume.quota_bytes) {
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
        report.waiting.push(why);
    }
}

fn space_changed(space: &Space) -> Error {
    coded(
        ErrorCode::ConflictRevision,
        format!("space `{}` changed meanwhile; look at it again", space.name),
    )
}
