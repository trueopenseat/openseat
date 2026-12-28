//! The volumes of the `process` kind (GX-26): each is a directory of the
//! Hub's user, `<storage.volumes_dir>/process/<id>`. Nothing is mounted: a
//! program finds the directory by its variable, whose value is replaced
//! (DL-23). Nothing enforces a quota or a read-only mount.

use crate::backend::{MadeVolume, VolumeUse, io_error};
use crate::error::mark_not_started;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::VolumeId;
use openseat_types::paths::Layout;
use openseat_types::shared::{files, volumes};
use openseat_types::spec::{VolumeMount, VolumeMountsError, check_volume_mounts};
use std::collections::{BTreeMap, HashSet};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;

/// Why there is no hard quota.
pub(super) const NO_HARD_QUOTA: &str =
    "a backend of the kind `process` only measures a volume; it cannot enforce a quota";

/// The variables that name a volume's place.
const VARIABLE: &str = "OPENSEAT_VOLUME_";

/// Refuses a hard quota.
pub(super) fn only_measured(hard: bool) -> Result<()> {
    if hard {
        return Err(Error::new(ErrorCode::VolumeQuotaUnavailable, NO_HARD_QUOTA));
    }
    Ok(())
}

fn unknown(id: VolumeId) -> Error {
    crate::error::unknown_volume(format!("there is no volume {id} here"))
}

pub(super) async fn create(layout: &Layout, id: VolumeId, hard: bool) -> Result<MadeVolume> {
    only_measured(hard)?;
    let dir = layout.process_volume(id);
    volumes::look(move || {
        files::gate()?;
        let mut private = std::fs::DirBuilder::new();
        private.mode(0o700);
        if let Some(parent) = dir.parent() {
            private.recursive(true).create(parent)?;
        }
        private.recursive(false).create(&dir)
    })
    .await
    .map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => {
            crate::error::refused("the volume", format!("there is a volume {id} already"))
        }
        _ => io_error("cannot make the volume's directory", &e),
    })?;
    Ok(MadeVolume::default())
}

pub(super) async fn measure(layout: &Layout, id: VolumeId) -> Result<VolumeUse> {
    let dir = layout.process_volume(id);
    answers(&dir)
        .await
        .map_err(|e| io_error("cannot measure the volume", &e))?;
    files::long(move || measure_tree(&dir))
        .await
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => unknown(id),
            _ => io_error("cannot measure the volume", &e),
        })
}

/// Whether something uses the volume is the store's to check. A tree deeper
/// than [`crate::runs::MAX_DEPTH`] is not removed: the error says so, and
/// what is left stays for the person who runs these tests.
pub(super) async fn remove(layout: &Layout, id: VolumeId) -> Result<bool> {
    let dir = layout.process_volume(id);
    answers(&dir)
        .await
        .map_err(|e| io_error("cannot remove the volume", &e))?;
    files::long(move || {
        if !is_there(&dir)? {
            return Ok(false);
        }
        crate::runs::remove_tree(&dir).map(|()| true)
    })
    .await
    .map_err(|e| io_error("cannot remove the volume", &e))
}

/// Whether the volume is there. No long work is begun in a directory that
/// does not answer: it would keep its thread.
async fn answers(dir: &Path) -> io::Result<bool> {
    let dir = dir.to_owned();
    volumes::look(move || is_there(&dir)).await
}

fn is_there(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Counts what the helper counts: everything below the top by its blocks, a
/// file with several names once, no link and no other file system entered.
/// Unlike the helper it goes by path: a directory that is swapped for a
/// link meanwhile can make it count what is outside. It only reads, and the
/// kind is for testing. Every file is of one user here, so none is
/// unshared.
fn measure_tree(top: &Path) -> io::Result<VolumeUse> {
    let meta = std::fs::symlink_metadata(top)?;
    if !meta.is_dir() {
        return Err(io::Error::other("it is not a directory"));
    }
    let device = meta.dev();
    let mut counted = VolumeUse::default();
    let mut linked = HashSet::new();
    let mut open = vec![top.to_path_buf()];
    while let Some(dir) = open.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            // Removed since it was listed.
            Err(e) if e.kind() == io::ErrorKind::NotFound && dir != top => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            // Of the entry itself, not of what a link names.
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if meta.dev() != device {
                continue;
            }
            if meta.is_dir() {
                open.push(entry.path());
            } else if meta.nlink() > 1 && !linked.insert(meta.ino()) {
                continue;
            } else {
                counted.files += 1;
            }
            counted.bytes = counted.bytes.saturating_add(meta.blocks() * 512);
        }
    }
    Ok(counted)
}

/// Gives a start its volumes: each must be there, and the variable that
/// names a mount's target names the volume's directory instead. Comes
/// before the start makes anything.
pub(super) async fn give(
    layout: &Layout,
    mounts: &[VolumeMount],
    env: &mut BTreeMap<String, String>,
) -> Result<()> {
    if mounts.is_empty() {
        return Ok(());
    }
    check_volume_mounts(mounts).map_err(|e| {
        let (code, why) = match e {
            VolumeMountsError::TooMany(why) => (ErrorCode::VolumeTooMany, why),
            VolumeMountsError::Target(why) => (ErrorCode::VolumePathInvalid, why),
        };
        mark_not_started(Error::new(code, why))
    })?;
    let mut places = Vec::new();
    for mount in mounts {
        let dir = layout.process_volume(mount.volume_id);
        let looked = dir.clone();
        let is_dir = volumes::look(move || match std::fs::symlink_metadata(&looked) {
            Ok(meta) => Ok(meta.is_dir()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        })
        .await
        .map_err(|e| mark_not_started(io_error("cannot look at a volume", &e)))?;
        if !is_dir {
            return Err(mark_not_started(unknown(mount.volume_id)));
        }
        if mount.read_only {
            tracing::warn!(
                "the volume {} is mounted read-only, which a backend of the kind `process` does \
                 not enforce",
                mount.volume_id
            );
        }
        places.push((&mount.target, dir));
    }
    for (_, value) in env
        .iter_mut()
        .filter(|(name, _)| name.starts_with(VARIABLE))
    {
        let place = places
            .iter()
            .find(|(target, _)| target.as_path() == Path::new(value.as_str()));
        if let Some((_, dir)) = place {
            *value = dir.display().to_string();
        }
    }
    Ok(())
}
