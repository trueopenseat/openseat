//! The volumes of galaxies on the kind (GX-24 to GX-30, GX4).
//!
//! A volume is the directory `<volumes_dir>/podman/<backend>/<id>`: the
//! runtime user's, of a group the Hub chose, with mode 2770. The Hub's own
//! user can neither make, read nor remove it: everything is done by
//! maintenance containers ([`super::maint`], `openseat_shim::volume`), and
//! only its hard quota is set by openseat-helper.
//!
//! **What is mounted.** A start asks the Hub's records for the group of each
//! volume, and maintenance whether each is there, finished and of that
//! group; the plan then names the volumes by id, and `spec::check` lets only
//! the source computed from that id go to a place under `/mnt`. A container
//! keeps the volumes it was started with. Builds, probes and self-tests
//! have none.
//!
//! **A hard quota** is set while the volume is empty and before anything
//! mounts it. Until the helper said that it is set, a file beside the volume
//! says that it is not: a Hub that ends in between leaves a volume that
//! nothing mounts and that the next removal takes.
//!
//! **In use.** In this process, a start holds its volumes until its
//! container runs, and making or removing one excludes everything else on
//! it. What runs already is found by the label [`VOLUMES_LABEL`] of its
//! container. The answer is then busy, and the call may be repeated.
//!
//! Each operation looks anew at the host ([`PodmanBackend::volumes_here`]):
//! a file system that is not mounted, or that does not answer, is an answer
//! there, before any container is made for it. The look is asked of the file
//! system itself, so after an operation that did not end, or whose container
//! stayed, no other begins before the file system answers. One that stops to
//! answer after the look still meets Podman.

use super::{Live, PodmanBackend, lock};
use crate::backend::{MadeVolume, VolumeSupport, VolumeUse};
use crate::error::mark_not_started;
use crate::podman::maint::{self, Maint, MaintError, MaintOp, Tree, status};
use crate::podman::spec::{self, HUB_LABEL};
use crate::podman::trees::SHORT_LIMIT;
use crate::systemd::helper_client::{HelperClient, HelperError};
use crate::systemd::protocol::HelperErrorCode;
use crate::systemd::volumes::{BUSY_FOR, no_hard_quota, volume_error, when_free};
use openseat_shim::volume::Measured;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::helper_protocol::MAX_VOLUME_QUOTA;
use openseat_types::id::VolumeId;
use openseat_types::spec::{VolumeMount, VolumeMountsError, check_volume_mounts};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

/// The ids of the volumes of a container, with commas between them; a
/// container without volumes has no such label.
pub const VOLUMES_LABEL: &str = "openseat.volumes";

/// How long a measure or a removal has: both walk the whole volume. What a
/// removal did not end is taken up by the next.
pub const WALK_LIMIT: Duration = Duration::from_secs(300);

/// How long a measure, and how long a removal waits for the one that walks
/// through another volume. Whoever waits longest is next. Nobody can tell
/// here whether a person or the Hub's own round asks for a measure, so all of
/// them wait shortly; a removal waits for longer than any walk takes.
pub const WALK_WAITS: (Duration, Duration) = (
    Duration::from_secs(10),
    WALK_LIMIT.saturating_add(Duration::from_secs(30)),
);

/// Makes the volume in `root`; `Ok(false)` when something is there.
pub async fn make(
    m: &Maint,
    root: &Path,
    id: VolumeId,
    gid: u32,
    unconfirmed: bool,
) -> std::result::Result<bool, MaintError> {
    let op = MaintOp::MakeVolume {
        id,
        gid,
        unconfirmed,
    };
    answered(m, root, &op, SHORT_LIMIT, status::SOMETHING_ELSE).await
}

/// Says that the quota of the volume is set.
pub async fn confirm(m: &Maint, root: &Path, id: VolumeId) -> std::result::Result<(), MaintError> {
    let tree = Tree::Volumes(root.to_path_buf());
    let op = MaintOp::ConfirmVolume { id };
    m.run_ok(&op, &tree, None, SHORT_LIMIT).await
}

/// Removes the volume, or what is left of it; `Ok(false)` when there is
/// nothing.
pub async fn remove(m: &Maint, root: &Path, id: VolumeId) -> std::result::Result<bool, MaintError> {
    let op = MaintOp::RemoveVolume { id };
    answered(m, root, &op, WALK_LIMIT, status::NOTHING).await
}

/// Runs `op`: whether it did it (0), or answered `not`.
async fn answered(
    m: &Maint,
    root: &Path,
    op: &MaintOp,
    limit: Duration,
    not: i32,
) -> std::result::Result<bool, MaintError> {
    let tree = Tree::Volumes(root.to_path_buf());
    let ended = m.run(op, &tree, None, limit).await?;
    match ended.status {
        Some(status::AS_ASKED) => Ok(true),
        Some(status) if status == not => Ok(false),
        status => Err(MaintError::Failed {
            op: op.word(),
            tree: tree.path(),
            status: status.unwrap_or(-1),
        }),
    }
}

/// Why a volume cannot be mounted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Missing {
    Nothing,
    /// No finished volume of its group: one half made or half removed, or
    /// something else.
    Else,
    /// Its hard quota was never confirmed.
    Unconfirmed,
}

/// Whether every one of `volumes`, each with its group, is there; else the
/// first that is not, by its place in the list.
pub async fn check(
    m: &Maint,
    root: &Path,
    volumes: &[(VolumeId, u32)],
) -> std::result::Result<Option<(usize, Missing)>, MaintError> {
    let tree = Tree::Volumes(root.to_path_buf());
    let op = MaintOp::CheckVolumes {
        volumes: volumes.to_vec(),
    };
    let ended = m.run(&op, &tree, None, SHORT_LIMIT).await?;
    let found = ended.status.unwrap_or(-1);
    if found == status::AS_ASKED {
        return Ok(None);
    }
    for (base, why) in [
        (status::VOLUME_NOTHING, Missing::Nothing),
        (status::VOLUME_ELSE, Missing::Else),
        (status::VOLUME_UNCONFIRMED, Missing::Unconfirmed),
    ] {
        if let Ok(at) = usize::try_from(found - base)
            && at < volumes.len()
        {
            return Ok(Some((at, why)));
        }
    }
    Err(MaintError::Failed {
        op: op.word(),
        tree: tree.path(),
        status: found,
    })
}

/// What the volume holds; `None` when there is no such volume.
pub async fn measure(
    m: &Maint,
    root: &Path,
    id: VolumeId,
    gid: u32,
) -> std::result::Result<Option<Measured>, MaintError> {
    match m.measure_volume(root, id, gid, WALK_LIMIT).await {
        Ok(measured) => Ok(Some(measured)),
        Err(MaintError::Failed {
            status: status::NOTHING | status::SOMETHING_ELSE,
            ..
        }) => Ok(None),
        // Podman makes or starts no container whose mount has no source.
        Err(e @ MaintError::Api(_)) => match check(m, root, &[(id, gid)]).await {
            Ok(Some((_, Missing::Nothing | Missing::Else))) => Ok(None),
            _ => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// What the kind keeps for its volumes.
#[derive(Debug, Default)]
pub(super) struct State {
    helper: Option<HelperClient>,
    /// `storage.project_ids` is set.
    project_ids: bool,
    /// The volumes something in this process works on: by how many starts,
    /// measures and quotas together, or [`ALONE`] by one that excludes all.
    held: Mutex<HashMap<VolumeId, u32>>,
    /// Held by the one measure or removal that walks through a volume.
    walk: tokio::sync::Mutex<()>,
}

const ALONE: u32 = u32::MAX;

/// Volumes held until this is dropped.
#[derive(Debug)]
pub(super) struct Held<'a> {
    of: &'a State,
    ids: Vec<VolumeId>,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut held = lock(&self.of.held);
        for id in &self.ids {
            match held.get_mut(id) {
                Some(n) if *n != ALONE && *n > 1 => *n -= 1,
                _ => {
                    held.remove(id);
                }
            }
        }
    }
}

impl State {
    /// Holds `ids`, all or none; `alone` when nothing else may.
    fn hold(&self, ids: Vec<VolumeId>, alone: bool) -> Result<Held<'_>> {
        let mut held = lock(&self.held);
        for id in &ids {
            match held.get(id) {
                Some(&n) if alone || n == ALONE => {
                    return Err(crate::error::busy(
                        "the volume",
                        format!(
                            "the volume {id} is in use: something else on this backend works on \
                             it now; try again later"
                        ),
                    ));
                }
                _ => {}
            }
        }
        for id in &ids {
            if alone {
                held.insert(*id, ALONE);
            } else {
                *held.entry(*id).or_insert(0) += 1;
            }
        }
        Ok(Held { of: self, ids })
    }
}

impl State {
    /// One walk through a volume at a time: it can take minutes, and the
    /// backend's few maintenance containers are for all of its work. Asked
    /// before the volume is held and before the host is looked at: whoever
    /// waits here stops no start, and what it saw is not old by then.
    async fn walks(&self, wait: Duration) -> Result<tokio::sync::MutexGuard<'_, ()>> {
        let turn = tokio::time::timeout(wait, self.walk.lock()).await;
        turn.map_err(|_| {
            crate::error::busy(
                "the volume",
                "a backend measures or removes one volume at a time, and does so now; try again \
                 later",
            )
        })
    }
}

/// What whoever asked for a hard quota is told when there is none. The
/// reason can name devices and programs of the host: it is for the log.
fn no_quota(why: &str) -> Error {
    tracing::warn!("no hard quota for a volume: {why}");
    Error::new(
        ErrorCode::VolumeQuotaUnavailable,
        "the hard quota of the volume cannot be set on this backend now; ask an administrator of \
         this Hub, who finds the reason in its log",
    )
}

/// The error of a hard quota that was not set. `new`: for a volume that was
/// made just now, so one that the helper does not know is not missing: the
/// helper reads another configuration, or the directories are not as the
/// set-up made them.
fn quota_error(e: HelperError, new: bool) -> Error {
    match &e {
        HelperError::Refused { code, .. } => match code {
            HelperErrorCode::VolumeUnknown if new => no_quota(&format!(
                "openseat-helper does not see the volume as one of this backend ({e}). Restart it \
                 when the configuration was changed since it started, and run the set-up of the \
                 host again"
            )),
            HelperErrorCode::Refused => no_quota(&e.to_string()),
            HelperErrorCode::UnsupportedVersion => no_quota(&no_helper(&e)),
            _ => volume_error(e),
        },
        _ => no_quota(&no_helper(&e)),
    }
}

/// What a helper that sets no quota said, and what to do.
fn no_helper(e: &HelperError) -> String {
    if e.is_unsupported_version() {
        return format!(
            "a hard quota is set by openseat-helper, and it is of an earlier release that cannot \
             do it for this backend ({e}). Upgrade openseat-helper to the Hub's release"
        );
    }
    match e {
        HelperError::Unavailable(_) => format!(
            "a hard quota is set by openseat-helper, and it does not answer ({e}). Install and \
             start it, or use volumes whose quota is only measured"
        ),
        _ => e.to_string(),
    }
}

fn unsupported(why: impl Into<String>) -> Error {
    Error::new(ErrorCode::VolumeUnsupported, why)
}

/// One more sentence at the end of what is said.
fn and(mut e: Error, more: &str) -> Error {
    e.message = format!("{}; {more}", e.message);
    e
}

impl PodmanBackend {
    /// Gives the kind openseat-helper, which sets the hard quotas of its
    /// volumes. `project_ids`: `storage.project_ids` is set. Without this no
    /// volume has a hard quota.
    #[must_use]
    pub fn with_volume_quotas(mut self, helper: HelperClient, project_ids: bool) -> Self {
        self.volumes.helper = Some(helper);
        self.volumes.project_ids = project_ids;
        self
    }

    /// Where the volumes are, or that there are none. The reason names
    /// paths of the host: it is for the log and for administrators, who see
    /// it in `check` and in `admin status`.
    async fn volumes_place(&self) -> Result<super::check::Volumes> {
        self.volumes_here().await.map_err(|why| {
            tracing::warn!(backend = %self.name(), "no volumes: {why}");
            unsupported(format!(
                "the backend `{}` has no volumes on its host now; ask an administrator of this \
                 Hub, who sees the reason with `openseat-hub check`",
                self.name()
            ))
        })
    }

    /// The look right before the container of a start is made, which can be
    /// long after the first: Podman would hang on a server that is lost.
    pub(super) async fn volumes_still_there(&self, volumes: &[VolumeMount]) -> Result<()> {
        if volumes.is_empty() {
            return Ok(());
        }
        let place = self.volumes_place().await;
        place.map(drop).map_err(mark_not_started)
    }

    /// [`Self::maint_error`] for the volumes in `root`, whose path on the
    /// host is not said: the message is for whoever uses the volume.
    fn failed(&self, what: &str, root: &Path, e: MaintError) -> Error {
        let mut e = self.maint_error(what, e);
        let root = root.display().to_string();
        if e.message.contains(&root) {
            tracing::warn!(backend = %self.name(), "{}", e.message);
            e.message = e.message.replace(&root, spec::VOLUMES_DIR);
        }
        e
    }

    pub(super) async fn volume_support_here(&self) -> VolumeSupport {
        let place = match self.volumes_here().await {
            Ok(place) => place,
            Err(why) => return VolumeSupport::none(why),
        };
        let reason =
            match no_hard_quota(&self.host.looks, self.volumes.project_ids, place.root).await {
                Some(why) => Some(why),
                None => self.quota_helper().await.err(),
            };
        VolumeSupport {
            volumes: true,
            hard_quota: reason.is_none(),
            reason,
        }
    }

    /// The helper that sets hard quotas, or why there is none. Whether the
    /// file system has them is the helper's to say, when it sets one.
    async fn quota_helper(&self) -> std::result::Result<&HelperClient, String> {
        let Some(helper) = &self.volumes.helper else {
            return Err("a hard quota is set by openseat-helper, and the Hub has none".to_owned());
        };
        match helper.require_volumes().await {
            Ok(()) => Ok(helper),
            Err(e) => Err(no_helper(&e)),
        }
    }

    async fn set_hard_quota(
        &self,
        helper: &HelperClient,
        id: VolumeId,
        quota: u64,
    ) -> std::result::Result<(), HelperError> {
        when_free(BUSY_FOR, || helper.volume_quota(self.name(), id, quota)).await
    }

    pub(super) async fn make_volume(
        &self,
        id: VolumeId,
        quota: u64,
        hard: bool,
        group: Option<u32>,
    ) -> Result<MadeVolume> {
        let live = self.live()?;
        let place = self.volumes_place().await?;
        let group = group.ok_or_else(|| {
            unsupported(
                "a volume on a backend of the kind `podman` needs a group, and none is given",
            )
        })?;
        in_range(id, group, place.gids)?;
        let _alone = self.volumes.hold(vec![id], true)?;
        // Before anything is made.
        let helper = if hard {
            let helper = self.quota_helper().await;
            Some(helper.map_err(|why| no_quota(&why))?)
        } else {
            None
        };
        let m = &live.maint;
        match make(m, &place.root, id, group, hard).await {
            Ok(true) => {}
            Ok(false) => {
                return Err(crate::error::refused(
                    "the volume",
                    format!("there is a volume {id} already"),
                ));
            }
            Err(e) => {
                // Made, though its container could not be deleted. What is
                // not known to be made here may be another's.
                let made = matches!(
                    &e,
                    MaintError::LeftOver {
                        status: Some(0),
                        ..
                    }
                );
                let e = self.failed("the volume was not made", &place.root, e);
                return Err(if made {
                    self.unmake(m, &place.root, id, e).await
                } else {
                    e
                });
            }
        }
        if let Some(helper) = helper {
            if let Err(e) = self.set_hard_quota(helper, id, quota).await {
                return Err(self.unmake(m, &place.root, id, quota_error(e, true)).await);
            }
            if let Err(e) = confirm(m, &place.root, id).await {
                let e = self.failed("the quota of the volume was not confirmed", &place.root, e);
                return Err(self.unmake(m, &place.root, id, e).await);
            }
        }
        Ok(MadeVolume {
            group_id: Some(group),
            // The helper chooses it and keeps it with the directory.
            project_id: None,
        })
    }

    /// Removes what a making that failed with `e` left. The volume is empty,
    /// so this is no walk. The failure may be that of the file system, so it
    /// is asked again first.
    async fn unmake(&self, m: &Maint, root: &Path, id: VolumeId, e: Error) -> Error {
        if let Err(why) = self.volumes_place().await {
            let left = "the volume that was begun is not removed yet";
            return and(e, &format!("{left}: {}", why.message));
        }
        match remove(m, root, id).await {
            Ok(_) => e,
            Err(left) => {
                let left = self.failed("the volume that was begun is not removed yet", root, left);
                and(e, &left.message)
            }
        }
    }

    pub(super) async fn set_volume_quota(
        &self,
        id: VolumeId,
        quota: u64,
        hard: bool,
    ) -> Result<()> {
        // A quota that is only measured is the Hub's number alone.
        if !hard {
            return Ok(());
        }
        let live = self.live()?;
        let place = self.volumes_place().await?;
        let _held = self.volumes.hold(vec![id], false)?;
        let helper = self.quota_helper().await.map_err(|why| no_quota(&why))?;
        self.set_hard_quota(helper, id, quota)
            .await
            .map_err(|e| quota_error(e, false))?;
        // One whose first quota was never confirmed has one now.
        confirm(&live.maint, &place.root, id)
            .await
            .map_err(|e| self.failed("the quota of the volume was not confirmed", &place.root, e))
    }

    pub(super) async fn volume_use(&self, id: VolumeId) -> Result<VolumeUse> {
        let _walk = self.volumes.walks(self.host.walk_waits.0).await?;
        let live = self.live()?;
        let place = self.volumes_place().await?;
        let unknown = || crate::error::unknown_volume(format!("this backend has no volume {id}"));
        let group = match self.records.volume_group(id).await {
            Ok(Some(group)) => group,
            Ok(None) => return Err(unknown()),
            Err(e) if e.code == ErrorCode::VolumeNotFound => return Err(unknown()),
            Err(e) => return Err(e),
        };
        in_range(id, group, place.gids)?;
        let _held = self.volumes.hold(vec![id], false)?;
        let measured = measure(&live.maint, &place.root, id, group)
            .await
            .map_err(|e| self.failed("the volume was not measured", &place.root, e))?
            .ok_or_else(unknown)?;
        Ok(VolumeUse {
            bytes: measured.bytes,
            files: measured.files,
            unshared: measured.unshared,
            unshared_paths: measured.unshared_paths,
        })
    }

    pub(super) async fn take_volume_away(&self, id: VolumeId) -> Result<bool> {
        let _walk = self.volumes.walks(self.host.walk_waits.1).await?;
        let live = self.live()?;
        let place = self.volumes_place().await?;
        let _alone = self.volumes.hold(vec![id], true)?;
        self.volume_unused(&live, id).await?;
        let mut removed = remove(&live.maint, &place.root, id).await;
        if let Err(e @ MaintError::Failed { .. }) = &removed
            && self.lift_quota(id, e).await
        {
            removed = remove(&live.maint, &place.root, id).await;
        }
        removed.map_err(|e| self.failed("the volume was not removed", &place.root, e))
    }

    /// Lifts the hard quota of a volume whose removal failed with `why`, and
    /// says whether it did: a removal moves directories, which a quota that
    /// is used up refuses. The volume is mounted nowhere any more, so nothing
    /// fills the room. The helper sets no quota of zero, and does not say
    /// what the limit is; so it is the highest there is. It refuses a volume
    /// that has no hard quota.
    async fn lift_quota(&self, id: VolumeId, why: &MaintError) -> bool {
        if !self.volumes.project_ids {
            return false;
        }
        let Ok(helper) = self.quota_helper().await else {
            return false;
        };
        let lifted = self.set_hard_quota(helper, id, MAX_VOLUME_QUOTA).await;
        match &lifted {
            Ok(()) => tracing::info!(
                backend = %self.name(),
                "the removal of volume {id} failed ({why}); its quota is lifted, and it is \
                 tried once more"
            ),
            Err(e) => tracing::info!(
                backend = %self.name(),
                "the removal of volume {id} failed ({why}), and it has no quota to lift: {e}"
            ),
        }
        lifted.is_ok()
    }

    /// Busy while a container of the Hub's that may run has the volume.
    async fn volume_unused(&self, live: &Live, id: VolumeId) -> Result<()> {
        let listed = live
            .client
            .list(HUB_LABEL, &live.hub_label)
            .await
            .map_err(|e| self.api_error("the containers cannot be listed", &e))?;
        let id = id.to_string();
        let uses = listed.iter().any(|c| {
            maint::may_run(c.state.as_deref())
                && c.labels
                    .get(VOLUMES_LABEL)
                    .is_some_and(|ids| ids.split(',').any(|other| other == id))
        });
        if uses {
            return Err(crate::error::busy(
                "the volume",
                format!("the volume {id} is in use: an app or a run that has it still runs"),
            ));
        }
        Ok(())
    }

    /// The volumes of a start, held until it is over. Every refusal comes
    /// before anything is made for the start, and is marked so.
    pub(super) async fn start_volumes(
        &self,
        live: &Live,
        mounts: &[VolumeMount],
    ) -> Result<(spec::Volumes, Option<Held<'_>>)> {
        if mounts.is_empty() {
            return Ok(Default::default());
        }
        let (planned, held) = self
            .find_volumes(live, mounts)
            .await
            .map_err(mark_not_started)?;
        Ok((planned, Some(held)))
    }

    async fn find_volumes(
        &self,
        live: &Live,
        mounts: &[VolumeMount],
    ) -> Result<(spec::Volumes, Held<'_>)> {
        check_volume_mounts(mounts).map_err(|e| {
            let code = match e {
                VolumeMountsError::TooMany(_) => ErrorCode::VolumeTooMany,
                VolumeMountsError::Target(_) => ErrorCode::VolumePathInvalid,
            };
            Error::new(code, e.to_string())
        })?;
        let held = self
            .volumes
            .hold(mounts.iter().map(|m| m.volume_id).collect(), false)?;
        let place = self.volumes_place().await?;
        let mut planned = spec::Volumes {
            root: place.root.clone(),
            volumes: Vec::new(),
        };
        for mount in mounts {
            let id = mount.volume_id;
            let group = self.records.volume_group(id).await?.ok_or_else(|| {
                unsupported(format!(
                    "the volume {id} has no group, so it was not made for a backend of the kind \
                     `podman`"
                ))
            })?;
            in_range(id, group, place.gids)?;
            planned.volumes.push(spec::PlannedVolume {
                id,
                target: mount.target.clone(),
                read_only: mount.read_only,
                group,
            });
        }
        let wanted: Vec<_> = planned.volumes.iter().map(|v| (v.id, v.group)).collect();
        let missing = check(&live.maint, &place.root, &wanted)
            .await
            .map_err(|e| self.failed("the volumes cannot be looked at", &place.root, e))?;
        if let Some((at, why)) = missing {
            let id = planned.volumes[at].id;
            return Err(match why {
                Missing::Nothing => Error::new(
                    ErrorCode::VolumeNotFound,
                    format!("this backend has no volume {id}"),
                ),
                Missing::Else => Error::new(
                    ErrorCode::VolumeNotFound,
                    format!(
                        "this backend has no finished volume {id}: its making or its removal was \
                         cut off. Remove it"
                    ),
                ),
                Missing::Unconfirmed => Error::new(
                    ErrorCode::VolumeQuotaUnavailable,
                    format!(
                        "the hard quota of the volume {id} was never confirmed, so it is not \
                         mounted. Set its quota again, or remove it"
                    ),
                ),
            });
        }
        Ok((planned, held))
    }
}

/// Refuses a group that is not one of the entry's volumes: after a change of
/// `volume_gids`, or of the records.
fn in_range(id: VolumeId, group: u32, (first, last): (u32, u32)) -> Result<()> {
    if (first..=last).contains(&group) {
        return Ok(());
    }
    Err(unsupported(format!(
        "the group {group} of the volume {id} is not in the range `volume_gids` of this backend, \
         [{first}, {last}]: give the range that it was made with"
    )))
}

/// The volumes' part of a plan: their mounts, the label, and what the shim
/// compares its groups with, before its `--`. Nothing without volumes.
pub(super) fn add_to_plan(plan: &mut spec::ContainerPlan, volumes: spec::Volumes) {
    if volumes.volumes.is_empty() {
        return;
    }
    plan.mounts.extend(volumes.mounts());
    let ids: Vec<String> = volumes.volumes.iter().map(|v| v.id.to_string()).collect();
    plan.labels.insert(VOLUMES_LABEL.to_owned(), ids.join(","));
    let dashes = plan.shim_args.iter().position(|a| a == "--");
    let at = dashes.unwrap_or(plan.shim_args.len());
    let own = [
        "--groups".to_owned(),
        volumes.groups_arg(),
        "--as".to_owned(),
        spec::user_arg(plan.user),
    ];
    plan.shim_args.splice(at..at, own);
    plan.volumes = volumes;
}
