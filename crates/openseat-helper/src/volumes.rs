//! Volumes of the `systemd` kind: `<volumes_dir>/systemd/<id>`, one
//! directory of `root:<gid>`, mode 2770, for each (GX-25).
//!
//! The helper keeps no list of them (DL-15). What a volume is, is read
//! from its directory: the group from its owner, the project id from its
//! attributes. The directory around them is root's alone, so nobody but
//! the helper makes, renames or replaces a volume.
//!
//! The helper's own unit may neither set the set-group-ID bit nor a quota.
//! Both are done by `openseat-helper volume-step`, in a transient unit that
//! ends at once (DL-16; `unit::volume_step`). The helper makes the empty
//! directory, tells the step its device and inode, and looks at the result
//! itself afterwards.
//!
//! A quota that the file system enforces is a project quota. The workspace
//! has no `unsafe`, and no safe wrapper of the two calls exists, so the
//! host's own programs do it: `chattr` and `lsattr` (e2fsprogs) for the
//! project id, `setquota` (package `quota`) for the limit. Whether the file
//! system has project quotas at all is read from `mountinfo`.

use crate::deadline::run_limited;
use crate::files::{self, FileError, VOLUME_MODE};
use crate::ids;
use crate::log::{Event, Record};
use crate::request::{Done, Helper, Policy, Refusal};
use crate::unit::{self, Handles};
use crate::users;
use openseat_types::helper_protocol::{HelperErrorCode, UnitState};
use openseat_types::id::VolumeId;
use openseat_types::paths::lexical;
use rustix::fs::{Dir, FileType, Mode, OFlags, Stat};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

/// The first argument of the program that does one step of a volume.
pub const STEP_COMMAND: &str = "volume-step";

/// The step's exit status when the quota could not be set. Any other
/// failure is 1.
pub const STEP_NO_QUOTA: u8 = 3;

/// The name of the directory of this kind's volumes in `volumes_dir`.
const KIND_DIR: &str = "systemd";

/// How long the helper waits for a step: longer than systemd lets it run.
const STEP_WAIT: Duration = Duration::from_secs(15);

/// How long one of the host's quota programs may take.
const PROGRAM_WAIT: Duration = Duration::from_secs(8);

/// How many ids or directories one question to a program names.
const BATCH: usize = 64;

/// The most paths [`Measured::unshared_paths`] holds.
const MAX_UNSHARED_PATHS: usize = 20;

/// The longest of these paths, in characters; a longer one is cut.
const MAX_SHOWN_PATH: usize = 1024;

/// How deep a volume may be to be measured: one open directory a level.
const MAX_MEASURE_DEPTH: usize = 512;

/// A volume the helper made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Made {
    pub gid: u32,
    pub project_id: Option<u32>,
}

/// What a volume holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Measured {
    /// The disk space of everything beneath the volume's directory, a file
    /// with several names counted once.
    pub bytes: u64,
    /// Everything beneath it that is not a directory.
    pub files: u64,
    /// Files and directories the volume's group can neither read nor
    /// write.
    pub unshared: u64,
    pub unshared_paths: Vec<String>,
}

/// What requests about volumes hold while they work.
#[derive(Debug, Default)]
pub(crate) struct Work {
    /// Held while a volume is made: two never choose the same project id.
    making: Mutex<()>,
    /// The volumes something is changing now.
    busy: Mutex<HashSet<VolumeId>>,
    /// Held while a volume is measured: one at a time.
    measuring: Mutex<()>,
}

/// A volume taken by a request that changes it, until dropped.
struct Taken<'a>(&'a Work, VolumeId);

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        lock(&self.0.busy).remove(&self.1);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The programs and the file that quotas need, as the host has them;
/// others only in tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotaTools {
    pub mountinfo: PathBuf,
    pub chattr: PathBuf,
    pub lsattr: PathBuf,
    pub setquota: PathBuf,
}

impl Default for QuotaTools {
    fn default() -> Self {
        Self {
            mountinfo: "/proc/self/mountinfo".into(),
            chattr: "/usr/bin/chattr".into(),
            lsattr: "/usr/bin/lsattr".into(),
            setquota: "/usr/sbin/setquota".into(),
        }
    }
}

/// The device whose `mountinfo` line says that it is `device`, when it has
/// project quotas and enforces them: XFS or ext4 with the option
/// `prjquota` (XFS also has `pquota`). Otherwise what is missing.
fn quota_device(mountinfo: &str, device: u64) -> Result<PathBuf, String> {
    let number = format!(
        "{}:{}",
        rustix::fs::major(device),
        rustix::fs::minor(device)
    );
    for line in mountinfo.lines() {
        // `id parent major:minor root point options [fields] - type source
        // options of the file system`
        let Some((mount, system)) = line.split_once(" - ") else {
            continue;
        };
        if mount.split(' ').nth(2) != Some(number.as_str()) {
            continue;
        }
        let mut fields = system.split(' ');
        let (Some(kind), Some(source), Some(options)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if !matches!(kind, "ext4" | "xfs") {
            return Err(format!("it is on {kind}; project quotas need XFS or ext4"));
        }
        if !options
            .split(',')
            .any(|o| matches!(o, "prjquota" | "pquota"))
        {
            return Err(format!(
                "its file system ({kind}) is mounted without project quotas; mount it with \
                 `prjquota`"
            ));
        }
        if !source.starts_with("/dev/") {
            return Err(format!("its file system has no device (`{source}`)"));
        }
        return Ok(source.into());
    }
    Err("its file system is not among the mounts".to_owned())
}

/// The project ids `lsattr -dp` printed, one for each directory it could
/// read: `<id> <flags> <path>`.
fn parse_projects(output: &str) -> Vec<(OsString, u32)> {
    output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let id = fields.next()?.parse().ok()?;
            Some((fields.nth(1)?.into(), id))
        })
        .collect()
}

/// A command that runs in the open directory `dir`: its arguments are
/// names in it, so nobody can put another directory in their place.
fn command_in(program: &Path, dir: impl AsFd) -> Command {
    let mut command = Command::new(program);
    // Opened by the child, where the descriptor still is until it runs the
    // program.
    command
        .current_dir(format!("/proc/self/fd/{}", dir.as_fd().as_raw_fd()))
        .env_clear()
        .env("LC_ALL", "C");
    command
}

impl QuotaTools {
    /// The device of the open directory's file system, when a project
    /// quota can be set and enforced there.
    fn device(&self, dir: impl AsFd) -> Result<PathBuf, String> {
        let stat = files::stat_fd(dir).map_err(|e| e.to_string())?;
        let mounts = std::fs::read_to_string(&self.mountinfo)
            .map_err(|e| format!("`{}` cannot be read: {e}", self.mountinfo.display()))?;
        let device = quota_device(&mounts, stat.st_dev)?;
        for (program, package) in [
            (&self.chattr, "e2fsprogs"),
            (&self.lsattr, "e2fsprogs"),
            (&self.setquota, "quota"),
        ] {
            if !program.is_file() {
                return Err(format!(
                    "there is no `{}`; install the package `{package}`",
                    program.display()
                ));
            }
        }
        Ok(device)
    }

    /// The project ids of `names`, directories in `parent`. One that is
    /// gone is left out; any other that cannot be read is an error.
    fn projects(&self, parent: &OwnedFd, names: &[OsString]) -> Result<BTreeSet<u32>, String> {
        let mut found = BTreeSet::new();
        for batch in names.chunks(BATCH) {
            let mut command = command_in(&self.lsattr, parent);
            command.arg("-dp").args(batch);
            let (_, output) = run_limited(&mut command, PROGRAM_WAIT)?;
            let read = parse_projects(&String::from_utf8_lossy(&output));
            for name in batch {
                match read.iter().find(|(of, _)| of == name) {
                    Some((_, id)) => {
                        found.insert(*id);
                    }
                    None if matches!(files::stat_at(parent, name), Ok(None)) => {}
                    None => {
                        return Err(format!(
                            "`{}` does not tell the project id of `{}`",
                            self.lsattr.display(),
                            name.to_string_lossy()
                        ));
                    }
                }
            }
        }
        Ok(found)
    }

    /// Runs one program that changes something.
    fn run(command: &mut Command) -> Result<(), String> {
        let program = command.get_program().to_string_lossy().into_owned();
        match run_limited(command, PROGRAM_WAIT)? {
            (status, _) if status.success() => Ok(()),
            (status, _) => Err(format!("`{program}` failed: {status}")),
        }
    }

    /// Gives the open, empty directory the project `project`, for itself
    /// and for all that is made in it.
    fn assign(&self, dir: &OwnedFd, project: u32) -> Result<(), String> {
        let mut command = command_in(&self.chattr, dir);
        command.args(["-p", &project.to_string(), "+P", "."]);
        Self::run(&mut command)
    }

    /// Limits `project` to `bytes`, rounded up to a KiB, on `device`.
    fn limit(&self, device: &Path, project: u32, bytes: u64) -> Result<(), String> {
        let mut command = Command::new(&self.setquota);
        command
            .env_clear()
            .env("LC_ALL", "C")
            .args(["-P", &project.to_string(), "0"])
            .arg(bytes.div_ceil(1024).to_string())
            .args(["0", "0"])
            .arg(device);
        Self::run(&mut command)
    }
}

/// What `volume-step` is told, as JSON on its command line. No secret is
/// in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    /// The directory of the volumes, `<volumes_dir>/systemd`.
    pub root: PathBuf,
    pub volume_id: VolumeId,
    /// Which directory the helper opened. Another one is refused.
    pub device: u64,
    pub inode: u64,
    /// The volume's group, for a new volume.
    pub gid: Option<u32>,
    pub quota: Option<StepQuota>,
}

/// The quota a step sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepQuota {
    pub project_id: u32,
    pub bytes: u64,
    /// Whether the directory gets the project id now, or has it.
    pub assign: bool,
}

/// Does one step; see [`Step`]. Fails with the status to exit with and
/// what happened.
pub fn run_step(json: &str, tools: &QuotaTools) -> Result<(), (u8, String)> {
    let failed = |e: FileError| (1, e.to_string());
    let step: Step =
        serde_json::from_str(json).map_err(|e| (1, format!("the step cannot be read: {e}")))?;
    let name = OsString::from(step.volume_id.to_string());
    let root = files::open_root(&step.root).map_err(failed)?;
    let dir = files::open_dir(&root, &name).map_err(failed)?;
    let stat = files::stat_fd(&dir).map_err(failed)?;
    if (stat.st_dev, stat.st_ino) != (step.device, step.inode) || stat.st_uid != 0 {
        return Err((
            1,
            format!(
                "the directory of volume {} is not the one the helper opened",
                step.volume_id
            ),
        ));
    }
    if let Some(gid) = step.gid {
        files::give_volume(&dir, &name, gid).map_err(failed)?;
    }
    if let Some(quota) = step.quota {
        let set = || {
            // The limit first: the volume is never without one once the
            // files made in it count.
            tools.limit(&tools.device(&dir)?, quota.project_id, quota.bytes)?;
            if quota.assign {
                tools.assign(&dir, quota.project_id)?;
            }
            Ok(())
        };
        set().map_err(|e: String| (STEP_NO_QUOTA, format!("the quota cannot be set: {e}")))?;
    }
    Ok(())
}

/// The directory `<volumes_dir>`. Inside the data directory, whose upper
/// parts the Hub's user can change, it is opened part by part and no link
/// is followed; elsewhere it is the operator's own path. `None` when it is
/// not there and `create` is false.
fn open_volumes_dir(policy: &Policy, create: bool) -> files::Result<Option<OwnedFd>> {
    let volumes = policy.layout.volumes_dir();
    let data = policy.layout.data_dir();
    let opened = match lexical(&volumes).strip_prefix(lexical(data)) {
        Ok(inside) => files::open_root(data).and_then(|mut dir| {
            for part in inside.iter() {
                dir = if create {
                    files::ensure_dir(&dir, part, policy.hub, 0o700)?
                } else {
                    files::open_dir(&dir, part)?
                };
            }
            Ok(dir)
        }),
        Err(_) => files::open_root(&volumes),
    };
    match opened {
        Ok(dir) => Ok(Some(dir)),
        Err(FileError::NotFound(_)) if !create => Ok(None),
        Err(FileError::NotFound(why)) => Err(FileError::Failed(format!(
            "`storage.volumes_dir` is not there ({why}); make the directory, and name it in \
             `ReadWritePaths=` of openseat-helper.service"
        ))),
        Err(e) => Err(e),
    }
}

/// The directory of this kind's volumes, `<volumes_dir>/systemd`: root's,
/// and only root can write to it.
fn open_kind_dir(policy: &Policy, create: bool) -> files::Result<Option<OwnedFd>> {
    let Some(volumes) = open_volumes_dir(policy, create)? else {
        return Ok(None);
    };
    let name = OsStr::new(KIND_DIR);
    let root = if create {
        files::ensure_dir(&volumes, name, Helper::ROOT, 0o700)?
    } else {
        match files::open_dir(&volumes, name) {
            Ok(root) => root,
            Err(FileError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        }
    };
    let stat = files::stat_fd(&root)?;
    if stat.st_uid != 0 || stat.st_mode & 0o022 != 0 {
        return Err(FileError::Refused(format!(
            "`{}` is not a directory of root that only root can write to; the helper makes it \
             itself",
            policy.layout.volumes_dir().join(KIND_DIR).display()
        )));
    }
    Ok(Some(root))
}

/// The group of what `stat` shows, when it is a volume this helper made:
/// a directory of root and of a group of `isolation.volume_gids`, mode
/// 2770.
fn volume_group(policy: &Policy, stat: &Stat) -> Option<u32> {
    (FileType::from_raw_mode(stat.st_mode) == FileType::Directory
        && stat.st_uid == 0
        && stat.st_mode & 0o7777 == VOLUME_MODE
        && policy.is_volume_gid(stat.st_gid))
    .then_some(stat.st_gid)
}

/// Writes the group record of every volume again, for
/// `request::restore_accounts`; call with the lock on the accounts held.
/// Returns what could not be done.
pub(crate) fn restore_groups(policy: &Policy) -> Vec<String> {
    let read = || -> files::Result<Vec<(OsString, Stat)>> {
        match open_kind_dir(policy, false)? {
            Some(root) => files::entries(&root),
            None => Ok(Vec::new()),
        }
    };
    let entries = match read() {
        Ok(entries) => entries,
        Err(e) => return vec![format!("the groups of volumes are not written again: {e}")],
    };
    // An error here is also reported for the accounts of spaces.
    let dynamic = ids::dynamic_ids(&policy.dynamic_uid_dir).unwrap_or_default();
    let mut problems = Vec::new();
    for (name, stat) in entries {
        let Some(gid) = volume_group(policy, &stat) else {
            continue;
        };
        let volume = name.to_string_lossy();
        if dynamic.contains(&gid) {
            problems.push(format!(
                "systemd has given id {gid}, the group of volume {volume}, to a dynamic user; \
                 stop that service, and choose `isolation.volume_gids` outside 61184 to 65519"
            ));
        }
        if let Err(e) = users::ensure_volume_group(&policy.userdb, policy.layout.prefix(), gid) {
            problems.push(format!("volume {volume}: {e}"));
        }
    }
    problems
}

fn unknown(id: VolumeId, why: &str) -> Refusal {
    Refusal::new(
        HelperErrorCode::VolumeUnknown,
        format!("volume {id} is not one this helper made: {why}"),
    )
}

fn no_quota(why: impl std::fmt::Display) -> Refusal {
    Refusal::new(
        HelperErrorCode::VolumeQuotaUnavailable,
        format!("a project quota cannot be set in `storage.volumes_dir`: {why}"),
    )
}

/// The volumes of the `systemd` kind of one helper.
pub struct Volumes<'a> {
    helper: &'a Helper,
    /// `<volumes_dir>/systemd`, or nothing where no volume was made yet.
    root: Option<OwnedFd>,
}

impl Helper {
    /// The volumes, to look at or to change those that are there.
    pub fn volumes(&self) -> Done<Volumes<'_>> {
        Ok(Volumes {
            helper: self,
            root: open_kind_dir(&self.policy, false)?,
        })
    }
}

impl Volumes<'_> {
    /// Takes the volume for a change. Busy while another request has it.
    fn take(&self, id: VolumeId) -> Done<Taken<'_>> {
        let work = &self.helper.volume_work;
        if !lock(&work.busy).insert(id) {
            return Err(Refusal::new(
                HelperErrorCode::Busy,
                format!("another request works on volume {id}; ask again when it is done"),
            ));
        }
        Ok(Taken(work, id))
    }

    /// Makes a volume with a group of its own, and with a project quota of
    /// `quota` bytes when it is `hard`. A failure leaves nothing.
    pub fn create(&self, id: VolumeId, quota: u64, hard: bool) -> Done<Made> {
        let _taken = self.take(id)?;
        let _making = lock(&self.helper.volume_work.making);
        let policy = &self.helper.policy;
        if policy.volume_gids.is_none() {
            return Err(Refusal::new(
                HelperErrorCode::VolumeNoGid,
                "`isolation.volume_gids` is not set, so there are no groups for volumes; \
                 choose a range nothing on this host uses, for example [70000, 70999]",
            ));
        }
        let root = open_kind_dir(policy, true)?
            .ok_or_else(|| Refusal::failed("the directory of volumes was not made"))?;
        let name = OsString::from(id.to_string());
        let exists = || {
            Refusal::new(
                HelperErrorCode::VolumeExists,
                format!("there is a volume {id} already"),
            )
        };
        if files::stat_at(&root, &name)?.is_some() {
            return Err(exists());
        }
        let quota = match hard {
            true => Some(StepQuota {
                project_id: self.free_project(&root)?,
                bytes: quota,
                assign: true,
            }),
            false => None,
        };
        let gid = self.free_group(&root)?;
        // Until the step is done the directory is root's alone.
        let dir = match files::create_dir(&root, &name, Helper::ROOT, 0o700) {
            Ok(dir) => dir,
            Err(e) => {
                self.forget_group(gid);
                // Another node of a cluster was first.
                return Err(match e {
                    FileError::Refused(_) => exists(),
                    e => e.into(),
                });
            }
        };
        match self.finish(&root, &dir, id, gid, quota) {
            Ok(()) => Ok(Made {
                gid,
                project_id: quota.map(|q| q.project_id),
            }),
            Err(mut refusal) => {
                if let Err(e) = files::remove_tree(&root, &name) {
                    refusal
                        .message
                        .push_str(&format!("; what was made of it is still there: {e}"));
                }
                self.forget_group(gid);
                Err(refusal)
            }
        }
    }

    /// Makes the empty directory the volume of `gid`, and checks it.
    fn finish(
        &self,
        root: &OwnedFd,
        dir: &OwnedFd,
        id: VolumeId,
        gid: u32,
        quota: Option<StepQuota>,
    ) -> Done<()> {
        self.step(dir, id, Some(gid), quota)?;
        if volume_group(&self.helper.policy, &files::stat_fd(dir)?) != Some(gid) {
            return Err(Refusal::failed(format!(
                "the step of volume {id} ended and its directory is not {gid}'s with mode 2770"
            )));
        }
        // Two nodes of a cluster can choose the same group at once: each
        // sees the other's directory now, and neither keeps it.
        let name = OsString::from(id.to_string());
        if files::entries(root)?
            .iter()
            .any(|(other, stat)| *other != name && stat.st_gid == gid)
        {
            return Err(Refusal::new(
                HelperErrorCode::Busy,
                format!("another volume was given group {gid} at the same moment; ask again"),
            ));
        }
        Ok(())
    }

    /// Sets another quota on a volume that has a project quota.
    pub fn resize(&self, id: VolumeId, quota: u64) -> Done<()> {
        let _taken = self.take(id)?;
        let (dir, _) = self.open(id)?;
        let policy = &self.helper.policy;
        policy.quota_tools.device(&dir).map_err(no_quota)?;
        let project = policy
            .quota_tools
            .projects(&dir, &[".".into()])
            .map_err(no_quota)?
            .into_iter()
            .find(|project| policy.is_volume_project(*project))
            .ok_or_else(|| {
                no_quota(format!(
                    "volume {id} has no project id of `storage.project_ids`, so its quota is \
                     only measured"
                ))
            })?;
        self.step(
            &dir,
            id,
            None,
            Some(StepQuota {
                project_id: project,
                bytes: quota,
                assign: false,
            }),
        )
    }

    /// Counts what a volume holds. One measure at a time; `stop` is asked
    /// before each entry, and ends it: the caller's time is over.
    pub fn measure(&self, id: VolumeId, stop: &dyn Fn() -> bool) -> Done<Measured> {
        let Ok(_measuring) = self.helper.volume_work.measuring.try_lock() else {
            return Err(Refusal::new(
                HelperErrorCode::Busy,
                "another volume is being measured; ask again when it is done",
            ));
        };
        let (dir, gid) = self.open(id)?;
        measure_tree(dir, gid, stop)
    }

    /// Removes a volume with everything in it, or what a failure left of
    /// one, and its group record. Says whether there was one.
    pub fn remove(&self, id: VolumeId) -> Done<bool> {
        let _taken = self.take(id)?;
        let Some(root) = &self.root else {
            return Ok(false);
        };
        let name = OsString::from(id.to_string());
        let Some(stat) = files::stat_at(root, &name)? else {
            return Ok(false);
        };
        if let Some(removal) = files::remove_tree(root, &name)? {
            self.helper.note_removal(&format!("volume {id}"), &removal);
        }
        // Last: while the directory is there its group is the volume's.
        if let Some(gid) = volume_group(&self.helper.policy, &stat) {
            self.forget_group(gid);
        }
        Ok(true)
    }

    /// The volume as an open directory, with the group it belongs to.
    /// Unknown when this helper did not make it: a link, or a directory
    /// that is not root's, of a group outside `isolation.volume_gids` or of
    /// another mode than 2770.
    pub fn open(&self, id: VolumeId) -> Done<(OwnedFd, u32)> {
        let Some(root) = &self.root else {
            return Err(unknown(id, "there is no volume yet"));
        };
        let dir = files::open_dir(root, OsStr::new(&id.to_string())).map_err(|e| match e {
            FileError::NotFound(_) => unknown(id, "it has no directory"),
            FileError::Refused(why) => unknown(id, &why),
            e => e.into(),
        })?;
        let gid = volume_group(&self.helper.policy, &files::stat_fd(&dir)?).ok_or_else(|| {
            unknown(
                id,
                "its directory is not root's, or not of a group of `isolation.volume_gids`, or \
                 has not mode 2770",
            )
        })?;
        Ok((dir, gid))
    }

    /// Sets the quota of a volume of the `podman` entry `backend` (DL-17).
    /// Only the name is checked in this release: the entry's ids, which the
    /// directory must belong to, come with volumes on `podman` (GX4), and
    /// until then nothing is changed there.
    pub fn quota_of(&self, backend: &str, id: VolumeId, _quota: u64) -> Done<()> {
        if !self
            .helper
            .policy
            .podman_backends
            .iter()
            .any(|b| b == backend)
        {
            return Err(unknown(
                id,
                &format!("the configuration has no `podman` backend `{backend}`"),
            ));
        }
        Err(no_quota(
            "this release of the helper sets none on the volumes of a `podman` backend",
        ))
    }

    /// The lowest group of `isolation.volume_gids` that nothing uses: no
    /// volume, no process (as its group or a supplementary one), no
    /// dynamic user, no record and no account or group of the host. Its
    /// record is written, which keeps it.
    fn free_group(&self, root: &OwnedFd) -> Done<u32> {
        let policy = &self.helper.policy;
        let mut used: BTreeSet<u32> = files::entries(root)?
            .iter()
            .map(|(_, stat)| stat.st_gid)
            .collect();
        used.extend(ids::dynamic_ids(&policy.dynamic_uid_dir).map_err(Refusal::failed)?);
        let processes = self.helper.processes()?;
        used.extend(processes.ids());
        used.extend(processes.groups());
        let (first, last) = policy.volume_gids.unwrap_or((1, 0));
        let mut candidates = (first..=last).filter(|gid| *gid != 0 && !used.contains(gid));
        loop {
            let batch: Vec<u32> = candidates.by_ref().take(BATCH).collect();
            if batch.is_empty() {
                return Err(Refusal::new(
                    HelperErrorCode::VolumeNoGid,
                    "every group of `isolation.volume_gids` is in use; widen the range or \
                     remove volumes",
                ));
            }
            let named = ids::named(&policy.getent, &batch).map_err(Refusal::failed)?;
            for gid in batch.into_iter().filter(|gid| !named.contains(gid)) {
                // The choice itself is made under the lock every helper of
                // the host takes; the questions above are not (C130(4)).
                let _accounts = self
                    .helper
                    .lock_accounts(&format!("writing the group of volume group {gid}"))?;
                if users::recorded(&policy.userdb, gid).is_some() {
                    continue;
                }
                users::ensure_volume_group(&policy.userdb, policy.layout.prefix(), gid)
                    .map_err(Refusal::failed)?;
                // As for a space's id: the record first, then systemd's
                // own list again (J1).
                let dynamic = ids::dynamic_ids(&policy.dynamic_uid_dir);
                if dynamic
                    .as_ref()
                    .is_ok_and(|dynamic| !dynamic.contains(&gid))
                {
                    return Ok(gid);
                }
                users::remove_volume_group(&policy.userdb, policy.layout.prefix(), gid);
                dynamic.map_err(Refusal::failed)?;
            }
        }
    }

    /// Removes the record of a group whose volume is gone, also when the
    /// lock on the accounts stays held: that is logged.
    fn forget_group(&self, gid: u32) {
        let policy = &self.helper.policy;
        let _accounts = self
            .helper
            .lock_accounts(&format!("removing the group of volume group {gid}"))
            .unwrap_or_else(|refusal| {
                self.helper
                    .log
                    .write(&Record::new(Event::Failed, refusal.message));
                None
            });
        users::remove_volume_group(&policy.userdb, policy.layout.prefix(), gid);
    }

    /// The lowest id of `storage.project_ids` that no volume has, of any
    /// kind. Call while no other volume is made.
    fn free_project(&self, root: &OwnedFd) -> Done<u32> {
        let policy = &self.helper.policy;
        let Some((first, last)) = policy.project_ids else {
            return Err(no_quota(
                "`storage.project_ids` is not set; choose a range no project uses, for example \
                 [500000, 500999]",
            ));
        };
        let tools = &policy.quota_tools;
        tools.device(root).map_err(no_quota)?;
        let names = |dir: &OwnedFd| -> Done<Vec<OsString>> {
            Ok(files::entries(dir)?
                .into_iter()
                .filter(|(_, stat)| FileType::from_raw_mode(stat.st_mode) == FileType::Directory)
                .map(|(name, _)| name)
                .collect())
        };
        let mut used = tools.projects(root, &names(root)?).map_err(no_quota)?;
        // `podman/<backend>/<volume>`, of the same `volumes_dir`.
        if let Some(volumes) = open_volumes_dir(policy, false)? {
            match files::open_dir(&volumes, OsStr::new("podman")) {
                Ok(podman) => {
                    for backend in names(&podman)? {
                        let backend = files::open_dir(&podman, &backend)?;
                        used.extend(
                            tools
                                .projects(&backend, &names(&backend)?)
                                .map_err(no_quota)?,
                        );
                    }
                }
                Err(FileError::NotFound(_)) => {}
                Err(e) => return Err(e.into()),
            }
        }
        (first..=last)
            .find(|project| *project != 0 && !used.contains(project))
            .ok_or_else(|| {
                no_quota(
                    "every id of `storage.project_ids` is in use; widen the range or remove \
                     volumes",
                )
            })
    }

    /// Runs `volume-step` on the open directory of a volume, in a unit of
    /// its own, and waits for its end.
    fn step(
        &self,
        dir: &OwnedFd,
        id: VolumeId,
        gid: Option<u32>,
        quota: Option<StepQuota>,
    ) -> Done<()> {
        let policy = &self.helper.policy;
        let systemd = &self.helper.systemd;
        let volumes_dir = policy.layout.volumes_dir();
        let stat = files::stat_fd(dir)?;
        let step = Step {
            root: volumes_dir.join(KIND_DIR),
            volume_id: id,
            device: stat.st_dev,
            inode: stat.st_ino,
            gid,
            quota,
        };
        let json = serde_json::to_string(&step)
            .map_err(|e| Refusal::failed(format!("the step cannot be written: {e}")))?;
        let unit = unit::volume_step(&policy.host, &volumes_dir, id, json);
        let end = || {
            let _ = systemd.stop(&unit.name);
            let _ = systemd.reset_failed(&unit.name);
        };
        // Left by a helper that ended while it waited.
        if systemd.status(&unit.name)?.is_some() {
            end();
        }
        let null = Helper::null()?;
        let since = SystemTime::now();
        systemd.start(
            &unit,
            Handles {
                environment: None,
                log: null.as_fd(),
                null: null.as_fd(),
            },
        )?;
        let deadline = Instant::now() + STEP_WAIT;
        let ended = loop {
            let record = systemd.status(&unit.name)?;
            match record.as_ref().map(|r| r.info.state) {
                Some(UnitState::Exited) => break Ok(()),
                Some(UnitState::Failed) => break Err(record.and_then(|r| r.info.exit_code)),
                None => break Err(None),
                Some(_) if Instant::now() >= deadline => break Err(None),
                Some(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        end();
        let Err(status) = ended else {
            return Ok(());
        };
        let said = systemd
            .journal(
                &unit.name,
                since.checked_sub(Duration::from_secs(1)).unwrap_or(since),
            )
            .into_iter()
            .rfind(|line| line.starts_with("openseat-helper: "));
        let why = said.unwrap_or_else(|| format!("`journalctl -u {}` says why", unit.name));
        Err(if status == Some(i32::from(STEP_NO_QUOTA)) {
            no_quota(why)
        } else {
            Refusal::failed(format!("the step of volume {id} failed: {why}"))
        })
    }
}

/// Counts what is beneath the open directory `top`; see
/// [`Volumes::measure`]. No link is followed and nothing on another file
/// system is entered. Nothing is changed, so an entry that is gone or is
/// swapped while the walk runs is left out.
fn measure_tree(top: OwnedFd, gid: u32, stop: &dyn Fn() -> bool) -> Done<Measured> {
    let read = |e: rustix::io::Errno| Refusal::failed(format!("the volume cannot be read: {e}"));
    let device = files::stat_fd(&top)?.st_dev;
    let mut measured = Measured::default();
    // Files with several names, by inode.
    let mut linked = HashSet::new();
    // The open directories from the top down, on the heap: the content
    // chooses how deep they go. Each with its path inside the volume.
    let mut open = vec![(Dir::new(top).map_err(read)?, PathBuf::new())];
    while let Some((dir, path)) = open.last_mut() {
        if stop() {
            return Err(Refusal::failed(
                "the measure stopped because the Hub's call ended",
            ));
        }
        let Some(entry) = dir.next() else {
            open.pop();
            continue;
        };
        let entry = entry.map_err(read)?;
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        if name == "." || name == ".." {
            continue;
        }
        let parent = dir.fd().map_err(read)?;
        let Some(stat) = files::stat_at(parent, name)? else {
            continue;
        };
        if stat.st_dev != device {
            continue;
        }
        let path = path.join(name);
        let kind = FileType::from_raw_mode(stat.st_mode);
        let first = kind == FileType::Directory || stat.st_nlink < 2 || linked.insert(stat.st_ino);
        if first {
            measured.bytes = measured
                .bytes
                .saturating_add(u64::try_from(stat.st_blocks).unwrap_or(0) * 512);
        }
        if kind != FileType::Directory && first {
            measured.files += 1;
        }
        // The group's bits where the entry is of the group, else those of
        // everyone else.
        let bits = if stat.st_gid == gid {
            stat.st_mode >> 3
        } else {
            stat.st_mode
        };
        if kind != FileType::Symlink && bits & 0o6 == 0 {
            measured.unshared += 1;
            if measured.unshared_paths.len() < MAX_UNSHARED_PATHS {
                measured.unshared_paths.push(shown(&path));
            }
        }
        if kind != FileType::Directory {
            continue;
        }
        if open.len() >= MAX_MEASURE_DEPTH {
            return Err(Refusal::refused(format!(
                "the volume has directories more than {MAX_MEASURE_DEPTH} levels deep and \
                 cannot be measured"
            )));
        }
        let parent = open
            .last()
            .map(|(dir, _)| dir.fd())
            .transpose()
            .map_err(read)?;
        let Some(parent) = parent else { break };
        let name = path.file_name().unwrap_or_default();
        match rustix::fs::openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(child) if files::stat_fd(&child)?.st_dev == device => {
                open.push((Dir::new(child).map_err(read)?, path));
            }
            Ok(_) => {}
            Err(rustix::io::Errno::NOENT | rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => {
            }
            Err(e) => return Err(read(e)),
        }
    }
    Ok(measured)
}

/// A path the content chose, as text: control characters replaced, cut at
/// [`MAX_SHOWN_PATH`].
fn shown(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .take(MAX_SHOWN_PATH)
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}
