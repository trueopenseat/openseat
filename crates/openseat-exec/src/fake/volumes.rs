//! The fake backend's volumes: in memory, with what a test sets of them.

use super::Inner;
use crate::backend::{MadeVolume, Status, VolumeSupport, VolumeUse};
use crate::error::mark_not_started;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::VolumeId;
use openseat_types::spec::{RunStatus, VolumeMount};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Volume {
    pub(super) quota: u64,
    pub(super) hard: bool,
    pub(super) holds: VolumeUse,
}

pub(super) struct Volumes {
    pub(super) support: VolumeSupport,
    pub(super) made: BTreeMap<VolumeId, Volume>,
    /// How many were made: each gets a group and a project of its own.
    count: u32,
    /// What a call fails with, by its name, while set.
    pub(super) errors: BTreeMap<&'static str, Error>,
    /// How many more calls answer busy, by name.
    pub(super) busy: BTreeMap<&'static str, u32>,
    /// Creations wait while this is set.
    pub(super) held: bool,
    /// The calls that wait while they are named here.
    pub(super) held_calls: BTreeSet<&'static str>,
}

impl Default for Volumes {
    fn default() -> Self {
        Self {
            support: VolumeSupport {
                volumes: true,
                hard_quota: true,
                reason: None,
            },
            made: BTreeMap::new(),
            count: 0,
            errors: BTreeMap::new(),
            busy: BTreeMap::new(),
            held: false,
            held_calls: BTreeSet::new(),
        }
    }
}

fn unknown(id: VolumeId) -> Error {
    crate::error::unknown_volume(format!("there is no volume {id} here"))
}

fn busy(why: &str) -> Error {
    crate::error::busy("the volume", why)
}

impl Volumes {
    /// What the call `name` fails with whatever it is asked.
    fn may(&mut self, name: &'static str) -> Result<()> {
        if !self.support.volumes {
            let why = self.support.reason.clone().unwrap_or_default();
            return Err(Error::new(ErrorCode::VolumeUnsupported, why));
        }
        if let Some(left) = self.busy.get_mut(name).filter(|left| **left > 0) {
            *left -= 1;
            return Err(busy("another request works on the volume"));
        }
        self.errors.get(name).cloned().map_or(Ok(()), Err)
    }

    pub(super) fn create(
        &mut self,
        id: VolumeId,
        quota: u64,
        hard: bool,
        group: Option<u32>,
    ) -> Result<MadeVolume> {
        self.may("create_volume")?;
        if hard && !self.support.hard_quota {
            let why = self.support.reason.clone().unwrap_or_default();
            return Err(Error::new(ErrorCode::VolumeQuotaUnavailable, why));
        }
        if self.made.contains_key(&id) {
            return Err(crate::error::refused(
                "the volume",
                format!("there is a volume {id} already"),
            ));
        }
        self.count += 1;
        let holds = VolumeUse::default();
        self.made.insert(id, Volume { quota, hard, holds });
        Ok(MadeVolume {
            group_id: group.or(Some(70_000 + self.count)),
            project_id: hard.then_some(self.count),
        })
    }

    /// As the kinds do: without a hard quota nothing is set, and a volume
    /// that is not there is not noticed.
    pub(super) fn resize(&mut self, id: VolumeId, quota: u64, hard: bool) -> Result<()> {
        self.may("resize_volume")?;
        match self.made.get_mut(&id) {
            Some(volume) => volume.quota = quota,
            None if hard => return Err(unknown(id)),
            None => {}
        }
        Ok(())
    }

    pub(super) fn measure(&mut self, id: VolumeId) -> Result<VolumeUse> {
        self.may("measure_volume")?;
        let volume = self.made.get(&id).ok_or_else(|| unknown(id))?;
        Ok(volume.holds.clone())
    }

    pub(super) fn remove(&mut self, id: VolumeId, used: bool) -> Result<bool> {
        self.may("remove_volume")?;
        if used {
            return Err(busy("a process that uses the volume is running"));
        }
        Ok(self.made.remove(&id).is_some())
    }

    /// Whether a start may have these volumes.
    pub(super) fn may_mount(&self, mounts: &[VolumeMount]) -> Result<()> {
        if !self.support.volumes {
            crate::error::refuse_volumes(mounts, "fake")?;
        }
        match mounts
            .iter()
            .find(|mount| !self.made.contains_key(&mount.volume_id))
        {
            Some(mount) => Err(mark_not_started(unknown(mount.volume_id))),
            None => Ok(()),
        }
    }
}

impl Inner {
    /// Whether an instance or a run that is going mounts the volume.
    pub(super) fn uses_volume(&self, id: VolumeId) -> bool {
        let mounts = |volumes: &[VolumeMount]| volumes.iter().any(|m| m.volume_id == id);
        self.instances.values().any(|i| {
            !matches!(i.status(), Status::Exited { .. })
                && i.spec.as_ref().is_some_and(|spec| mounts(&spec.volumes))
        }) || self
            .runs
            .values()
            .any(|run| run.status == RunStatus::Running && mounts(&run.spec.volumes))
    }
}
