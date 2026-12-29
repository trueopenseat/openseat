//! Volumes of the `systemd` kind: `<volumes_dir>/systemd/<id>`, one
//! directory of `root:<gid>`, mode 2770, for each (GX-25).
//!
//! The helper keeps no list of them (DL-15). What a volume is, is read
//! from its directory: the group from its owner, the project id from its
//! attributes. The directory around them, `systemd`, is root's alone, so
//! nobody but the helper makes, renames or replaces a volume in it. Its
//! parent, `<volumes_dir>`, belongs to the Hub's user, who can rename
//! `systemd` as a whole and put something else in its place. That gains
//! nothing: what is there must again be a directory of root, no link, that
//! only root can write to (`open_kind_dir`), and a volume in it one of root
//! and of the range (`volume_group`). The Hub's user can make neither. All
//! work goes through the directories opened then, and the step compares
//! device and inode.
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
//! project id, `setquota` and `repquota` (package `quota`) for the limit.
//! What was set is read back: a program that ends well and did nothing
//! makes no volume. Whether the file
//! system has project quotas at all is read from `mountinfo`.
//!
//! A volume of a `podman` entry, `<volumes_dir>/podman/<backend>/<id>`, is
//! made by that entry's maintenance container. The helper sets its quota
//! only ([`Volumes::quota_of`], DL-17), and never its owner or mode. The
//! directory around it is the runtime user's, who can rename and replace
//! what is in it at any time. So everything is asked of, and done to, the
//! one directory that was opened, and the step refuses another.
//!
//! No project is given to two volumes. The directories say which projects
//! are given; but the Hub's user can rename `podman`, and the runtime user
//! what is in it, so that a volume is not found. So the step also asks the
//! file system, and gives no project that anything is still counted for:
//! the directory of a volume alone is one file ([`OWN_INODES`]). That is
//! what counts. The directories of `podman` entries are looked at as far as
//! that goes: nothing in them can keep others from their quotas.
//!
//! A step can be ended at any moment, also after it gave the project and
//! before it looked whether the volume was still empty. Until it has
//! looked, the project has the limit of [`PENDING`] files, which only root
//! can change and no quota has. A volume with such a project is not taken
//! for one that has its quota.

use crate::deadline::run_limited;
use crate::files::{self, FileError, Owner, VOLUME_MODE};
use crate::host::Accounts;
use crate::ids;
use crate::log::{Event, Record};
use crate::request::{Done, Helper, Policy, Refusal};
use crate::systemd::Systemd;
use crate::unit::{self, Handles};
use crate::users;
use openseat_types::helper_protocol::{HelperErrorCode, UnitState};
use openseat_types::id::VolumeId;
use openseat_types::paths::lexical;
use openseat_types::spec::{VolumeMount, VolumeMountsError};
use rustix::fs::{Dir, FileType, Mode, OFlags, Stat};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

/// The first argument of the program that does one step of a volume.
pub const STEP_COMMAND: &str = "volume-step";

/// A volume may hold one file, directory or link for each this many bytes
/// of its quota: without such a limit a program could use up the inodes of
/// the file system, which all volumes share.
pub const QUOTA_BYTES_PER_INODE: u64 = 16 * 1024;

/// The least number of inodes a volume with a quota may hold.
pub const QUOTA_MIN_INODES: u64 = 1024;

/// How much more than what was asked a limit may be when it is read back,
/// in KiB: XFS rounds up to its blocks, of 64 KiB at most.
const QUOTA_ROUNDING_KIB: u64 = 64;

/// The step's exit status when the quota could not be set. Any other
/// failure is 1.
pub const STEP_NO_QUOTA: u8 = 3;

/// The step's exit status when every project it could give is in use.
/// Nothing was changed.
pub const STEP_NO_PROJECT: u8 = 4;

/// The step's exit status when the directory that was to get a project is
/// not empty. It has none then.
pub const STEP_NOT_EMPTY: u8 = 5;

/// How many projects a step gives before it stops, when each turns out to
/// be another's too: somebody took it at the same moment.
const MAX_PROJECT_TRIES: usize = 3;

/// What the file system counts for a project that only the empty directory
/// of one volume has: the inode of the directory. The disk space says
/// nothing: ext4 gives an empty directory a block, and XFS none. A step
/// that finds another number gives no quota.
pub const OWN_INODES: u64 = 1;

/// The limit of inodes of a project whose volume was not yet seen to be
/// empty with it: nothing can be made in it. It must be less than
/// [`QUOTA_MIN_INODES`], which tells it from every quota. Exactly this, with
/// no limit of the disk space, is the mark; anything else below a quota was
/// set by somebody else.
const PENDING: u64 = OWN_INODES;

/// How long the programs of a step may take together until the project is
/// given, and until what was done is undone: less than the unit has
/// (`unit::VOLUME_STEP_TIME`, 10 s).
const STEP_WORK: Duration = Duration::from_secs(5);
const STEP_ALL: Duration = Duration::from_secs(8);

/// The name of the directory of this kind's volumes in `volumes_dir`.
const KIND_DIR: &str = "systemd";

/// The name of the directory of the `podman` entries' directories.
const PODMAN_DIR: &str = "podman";

/// How long the helper waits for a unit it stopped to be gone: longer than
/// `TimeoutStopUSec` of the step's unit.
const STOP_WAIT: Duration = Duration::from_secs(8);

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

/// How long, and how much, work on a volume may take, whatever its content
/// does; others only in tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeLimits {
    /// The longest one measure or one removal goes on, also while the
    /// caller waits.
    pub walk: Duration,
    /// How long the helper waits for a step: longer than systemd lets it
    /// run.
    pub step: Duration,
    /// How many files with several names a measure keeps in mind, to count
    /// each once.
    pub linked: usize,
    /// How long the directories of the `podman` entries are looked at for
    /// projects in use, and at how many names in them: all together for a
    /// new project, and each for a change.
    pub scan: Duration,
    pub scanned: usize,
}

impl Default for VolumeLimits {
    fn default() -> Self {
        Self {
            walk: Duration::from_secs(300),
            step: Duration::from_secs(15),
            linked: 1 << 20,
            scan: Duration::from_secs(3),
            scanned: 4096,
        }
    }
}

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
    /// Held while a volume is made, and while a removed one's group and
    /// project are given back: two never choose the same project id, and no
    /// removal takes away what a volume made meanwhile was given.
    making: Mutex<()>,
    /// The volumes a request works on now.
    busy: Mutex<HashMap<VolumeId, Use>>,
    /// Held while a volume is measured: one at a time.
    measuring: Mutex<()>,
}

/// What requests do with a volume now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Use {
    /// One makes, changes or removes it, and no other request has it.
    Change,
    /// So many start units that mount it. Two spaces that share a volume
    /// do not wait for each other.
    Starts(u32),
}

/// A volume taken by a request, until dropped.
struct Taken<'a>(&'a Work, VolumeId);

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        let mut busy = lock(&self.0.busy);
        match busy.get_mut(&self.1) {
            Some(Use::Starts(count)) if *count > 1 => *count -= 1,
            _ => {
                busy.remove(&self.1);
            }
        }
    }
}

/// A volume of a unit that is being started: open, and taken until the
/// unit's process has the volume's group, which then keeps it
/// ([`Volumes::remove`] looks for such processes). Without this, a removal
/// and a new volume could give the group to other files in between.
pub(crate) struct StartVolume<'a> {
    source: PathBuf,
    dir: OwnedFd,
    gid: u32,
    mount: &'a VolumeMount,
    _taken: Taken<'a>,
}

impl StartVolume<'_> {
    pub(crate) fn as_unit(&self) -> Done<unit::UnitVolume<'_>> {
        Ok(unit::UnitVolume {
            dir: crate::mounted::checked(&self.source, &self.dir)?,
            target: &self.mount.target,
            read_only: self.mount.read_only,
            gid: self.gid,
        })
    }
}

impl From<VolumeMountsError> for Refusal {
    fn from(error: VolumeMountsError) -> Self {
        let code = match error {
            VolumeMountsError::TooMany(_) => HelperErrorCode::VolumeTooMany,
            VolumeMountsError::Target(_) => HelperErrorCode::VolumeTargetInvalid,
        };
        Self::new(code, error.to_string())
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
    pub repquota: PathBuf,
    /// When the programs must have ended, where they share a time.
    pub until: Option<Instant>,
}

impl Default for QuotaTools {
    fn default() -> Self {
        Self {
            mountinfo: "/proc/self/mountinfo".into(),
            chattr: "/usr/bin/chattr".into(),
            lsattr: "/usr/bin/lsattr".into(),
            setquota: "/usr/sbin/setquota".into(),
            repquota: "/usr/sbin/repquota".into(),
            until: None,
        }
    }
}

/// The kind, the source and the options of the file system on `device`, by
/// its `mountinfo` line.
fn file_system(mountinfo: &str, device: u64) -> Option<(&str, &str, &str)> {
    let number = format!(
        "{}:{}",
        rustix::fs::major(device),
        rustix::fs::minor(device)
    );
    mountinfo.lines().find_map(|line| {
        // `id parent major:minor root point options [fields] - type source
        // options of the file system`
        let (mount, system) = line.split_once(" - ")?;
        if mount.split(' ').nth(2) != Some(number.as_str()) {
            return None;
        }
        let mut fields = system.split(' ');
        Some((fields.next()?, fields.next()?, fields.next()?))
    })
}

/// The device whose `mountinfo` line says that it is `device`, when it has
/// project quotas and enforces them: XFS or ext4 with the option
/// `prjquota` (XFS also has `pquota`). Otherwise what is missing.
fn quota_device(mountinfo: &str, device: u64) -> Result<PathBuf, String> {
    let (kind, source, options) = file_system(mountinfo, device)
        .ok_or_else(|| "its file system is not among the mounts".to_owned())?;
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
    Ok(source.into())
}

/// One line of `lsattr -dp`: `<id> <flags> <path>`. The path is the rest
/// of the line, whatever is in it.
fn parse_project(line: &str) -> Option<(u32, &str, &str)> {
    let (id, rest) = line.trim_start().split_once(' ')?;
    let (flags, path) = rest.trim_start().split_once(' ')?;
    Some((id.parse().ok()?, flags, path))
}

/// The name as a volume's, when it is one: only such names are given to a
/// program. Others in the directory of a `podman` backend are chosen by
/// whoever can write there.
fn volume_name(name: &OsStr) -> Option<&str> {
    let text = name.to_str()?;
    text.parse::<VolumeId>().is_ok().then_some(text)
}

/// The project of a directory, and whether what is made in it gets it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attributes {
    pub project_id: u32,
    pub inherit: bool,
}

/// What `repquota -Pnvp -O csv` says of a project.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Usage {
    /// What is counted for it, in KiB and in inodes.
    used: (u64, u64),
    /// Its hard limits, in KiB and in inodes; 0 is none.
    limits: (u64, u64),
}

/// The projects of the report. A project without a line has nothing.
fn parse_report(output: &str) -> Option<BTreeMap<u32, Usage>> {
    let mut found = BTreeMap::new();
    for line in output.lines() {
        // Project, two states, blocks (used, soft, hard, grace), files
        // (the same).
        let Some(line) = line.strip_prefix('#') else {
            continue;
        };
        let fields: Vec<&str> = line.split(',').collect();
        if fields.len() != 11 {
            return None;
        }
        let number = |at: usize| fields[at].parse().ok();
        let usage = Usage {
            used: (number(3)?, number(7)?),
            limits: (number(5)?, number(9)?),
        };
        if found.insert(fields[0].parse().ok()?, usage).is_some() {
            return None;
        }
    }
    Some(found)
}

/// The hard limits for a quota of `bytes`: KiB, rounded up, and inodes. A
/// quota of 0 is no limit at all.
fn hard_limits(bytes: u64) -> (u64, u64) {
    if bytes == 0 {
        return (0, 0);
    }
    (
        bytes.div_ceil(1024),
        bytes.div_ceil(QUOTA_BYTES_PER_INODE).max(QUOTA_MIN_INODES),
    )
}

/// Whether the host has `program`; if not, what to install.
fn installed(program: &Path, package: &str) -> Result<(), String> {
    if program.is_file() {
        return Ok(());
    }
    Err(format!(
        "there is no `{}`; install the package `{package}`",
        program.display()
    ))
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
    /// These, with `limit` from `start` for all they do from now on.
    fn within(&self, start: Instant, limit: Duration) -> Self {
        Self {
            until: Some(start + limit),
            ..self.clone()
        }
    }

    /// How long the next program may take.
    fn wait(&self) -> Result<Duration, String> {
        let Some(until) = self.until else {
            return Ok(PROGRAM_WAIT);
        };
        match until.saturating_duration_since(Instant::now()) {
            Duration::ZERO => Err("the programs of the quota took too long".to_owned()),
            left => Ok(left.min(PROGRAM_WAIT)),
        }
    }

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
            (&self.repquota, "quota"),
        ] {
            installed(program, package)?;
        }
        Ok(device)
    }

    /// Whether the open directory was given a hard quota: it has a project,
    /// of whatever range. The mount options do not count: a file system
    /// mounted without `prjquota` for now enforces the quota again later,
    /// with the projects its files have then. XFS and ext4 always have the
    /// device number of their mount, so one that is not among the mounts is
    /// of another kind (btrfs). So a host with volumes on XFS or ext4 needs
    /// `lsattr` also when no quota is enforced there.
    fn is_hard(&self, dir: &OwnedFd) -> Result<bool, String> {
        let stat = files::stat_fd(dir).map_err(|e| e.to_string())?;
        let mounts = std::fs::read_to_string(&self.mountinfo)
            .map_err(|e| format!("`{}` cannot be read: {e}", self.mountinfo.display()))?;
        if !file_system(&mounts, stat.st_dev)
            .is_some_and(|(kind, ..)| matches!(kind, "ext4" | "xfs"))
        {
            return Ok(false);
        }
        let projects = self.projects(dir, &["."])?;
        Ok(projects.into_iter().any(|project| project != 0))
    }

    /// The lines of `lsattr` for `names` in the open directory: exactly one
    /// for each, and none for anything else. A name that is gone meanwhile
    /// has none.
    fn attributes(&self, parent: &OwnedFd, names: &[&str]) -> Result<Vec<Attributes>, String> {
        installed(&self.lsattr, "e2fsprogs")?;
        let mut found = Vec::new();
        for batch in names.chunks(BATCH) {
            let mut command = command_in(&self.lsattr, parent);
            command.args(["-dp", "--"]).args(batch);
            let (_, output) = run_limited(&mut command, self.wait()?)?;
            let odd = |name: &str| {
                format!(
                    "`{}` does not tell the project id of `{name}`",
                    self.lsattr.display()
                )
            };
            let output = std::str::from_utf8(&output).map_err(|_| odd(batch[0]))?;
            let lines: Vec<_> = output.lines().map(parse_project).collect();
            let mut used = 0;
            for name in batch {
                let mut of = lines.iter().flatten().filter(|(_, _, path)| path == name);
                match (of.next(), of.next()) {
                    (Some((id, flags, _)), None) => {
                        used += 1;
                        found.push(Attributes {
                            project_id: *id,
                            inherit: flags.contains('P'),
                        });
                    }
                    (None, _) if matches!(files::stat_at(parent, OsStr::new(name)), Ok(None)) => {}
                    _ => return Err(odd(name)),
                }
            }
            if used != lines.len() {
                return Err(odd(batch[0]));
            }
        }
        Ok(found)
    }

    /// The project ids of `names`, directories in `parent`.
    fn projects(&self, parent: &OwnedFd, names: &[&str]) -> Result<BTreeSet<u32>, String> {
        let found = self.attributes(parent, names)?;
        Ok(found.into_iter().map(|found| found.project_id).collect())
    }

    /// The attributes of the open directory itself.
    fn own_attributes(&self, dir: &OwnedFd) -> Result<Attributes, String> {
        match self.attributes(dir, &["."])?.as_slice() {
            [own] => Ok(*own),
            _ => Err("the directory is gone".to_owned()),
        }
    }

    /// Runs one program that changes something.
    fn run(&self, command: &mut Command) -> Result<(), String> {
        let program = command.get_program().to_string_lossy().into_owned();
        match run_limited(command, self.wait()?)? {
            (status, _) if status.success() => Ok(()),
            (status, _) => Err(format!("`{program}` failed: {status}")),
        }
    }

    /// Gives the open directory a project, for itself and, with the flag,
    /// for all that is made in it.
    fn assign(&self, dir: &OwnedFd, wanted: Attributes) -> Result<(), String> {
        let mut command = command_in(&self.chattr, dir);
        let flag = if wanted.inherit { "+P" } else { "-P" };
        command.args(["-p", &wanted.project_id.to_string(), flag, "."]);
        self.run(&mut command)?;
        // Without the flag what is made in it would count for nobody.
        if self.own_attributes(dir)? == wanted {
            return Ok(());
        }
        Err(format!(
            "`{}` ended well and the directory has not project {}",
            self.chattr.display(),
            wanted.project_id
        ))
    }

    /// Takes a project away again: the open directory gets back what it had
    /// `before`, unless it has that. The limit goes too, but only once the
    /// directory has not the project any more, and nothing else has it.
    fn undo(
        &self,
        dir: &OwnedFd,
        device: &Path,
        project: u32,
        before: Attributes,
    ) -> Result<(), String> {
        if self.own_attributes(dir)? != before {
            self.assign(dir, before)?;
        }
        self.lift(device, project)
    }

    /// Takes the limit of `project` away, unless anything is counted for it:
    /// a volume that was not found among the directories keeps its limit.
    fn lift(&self, device: &Path, project: u32) -> Result<(), String> {
        let usage = self.usage(device, project)?;
        if usage.used != (0, 0) || usage.limits == (0, 0) {
            return Ok(());
        }
        self.limit(device, project, (0, 0)).map(|_| ())
    }

    /// What the file system on `device` says of its projects.
    fn report(&self, device: &Path) -> Result<BTreeMap<u32, Usage>, String> {
        let mut command = Command::new(&self.repquota);
        command
            .env_clear()
            .env("LC_ALL", "C")
            .args(["-P", "-n", "-v", "-p", "-O", "csv"])
            .arg(device);
        let (status, output) = run_limited(&mut command, self.wait()?)?;
        parse_report(&String::from_utf8_lossy(&output))
            .filter(|_| status.success())
            .ok_or_else(|| {
                format!(
                    "`{}` does not tell the limits of the projects",
                    self.repquota.display()
                )
            })
    }

    fn usage(&self, device: &Path, project: u32) -> Result<Usage, String> {
        Ok(self
            .report(device)?
            .get(&project)
            .copied()
            .unwrap_or_default())
    }

    /// Limits `project` on `device` to so many KiB and inodes; 0 is no
    /// limit. Returns what the file system says of the project then.
    fn limit(
        &self,
        device: &Path,
        project: u32,
        (blocks, inodes): (u64, u64),
    ) -> Result<Usage, String> {
        let mut command = Command::new(&self.setquota);
        command
            .env_clear()
            .env("LC_ALL", "C")
            .args(["-P", &project.to_string(), "0"])
            .arg(blocks.to_string())
            .args(["0", &inodes.to_string()])
            .arg(device);
        self.run(&mut command)?;
        let usage = self.usage(device, project)?;
        let read = usage.limits;
        let rounding = if blocks == 0 { 0 } else { QUOTA_ROUNDING_KIB };
        if read.1 != inodes || read.0 < blocks || read.0 > blocks + rounding {
            return Err(format!(
                "`{}` ended well and the limits of project {project} are {} KiB and {} files, \
                 not {blocks} and {inodes}",
                self.setquota.display(),
                read.0,
                read.1
            ));
        }
        Ok(usage)
    }
}

/// What `volume-step` is told, as JSON on its command line. No secret is
/// in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    /// Work on the directory of a volume.
    Volume(StepVolume),
    /// Set the quota of a volume of a `podman` entry.
    Podman(StepPodman),
    /// Take the limit of a project away that no volume has any more.
    Release(StepRelease),
}

/// The part of a step that works on a volume's directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepVolume {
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

/// The part of a step that sets the quota of a `podman` entry's volume.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepPodman {
    /// `<volumes_dir>`: the volume is `podman/<backend>/<volume_id>` in it.
    pub root: PathBuf,
    pub backend: String,
    pub volume_id: VolumeId,
    /// Which directory the helper opened, and whose it is. Another one, or
    /// one that is another's by now, is refused.
    pub device: u64,
    pub inode: u64,
    pub uid: u32,
    pub gid: u32,
    pub work: PodmanWork,
}

/// What a step does with a volume of a `podman` entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum PodmanWork {
    /// Set a quota. `before` is what the directory had when the helper
    /// opened it.
    Quota {
        quota: StepQuota,
        before: Attributes,
    },
    /// Give back `before`, after a step that did not come to its end. The
    /// limit of the project goes when it is one of `first` to `last`.
    Undo {
        before: Attributes,
        first: u32,
        last: u32,
    },
}

/// The step that takes a limit away.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepRelease {
    /// The directory of the volumes, and which one the helper opened.
    pub root: PathBuf,
    pub device: u64,
    pub inode: u64,
    pub project_id: u32,
}

/// The quota a step sets.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum StepQuota {
    /// The directory gets a project now.
    New(NewProject),
    /// It has this one, and gets another limit.
    Change { project_id: u32, bytes: u64 },
}

/// Which project a directory may get: the lowest of `first` to `last` that
/// nothing is counted for. The step chooses it, for only the step may ask
/// the file system.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewProject {
    pub first: u32,
    pub last: u32,
    /// Those of the volumes that were found, as first and last.
    pub taken: Vec<(u32, u32)>,
    pub bytes: u64,
}

impl NewProject {
    fn is_taken(&self, project: u32) -> bool {
        self.taken
            .iter()
            .any(|(first, last)| (first..=last).contains(&&project))
    }

    /// The project to give. Fails with how many are in use although no
    /// volume was found with them.
    fn choose(&self, report: &BTreeMap<u32, Usage>) -> Result<u32, usize> {
        let in_use = |project: &u32| {
            report
                .get(project)
                .is_some_and(|usage| usage.used != (0, 0))
        };
        (self.first..=self.last)
            .find(|project| *project != 0 && !self.is_taken(*project) && !in_use(project))
            .ok_or_else(|| {
                report
                    .range(self.first..=self.last)
                    .filter(|(project, _)| in_use(project) && !self.is_taken(**project))
                    .count()
            })
    }
}

/// Why a step gave no quota: the status to exit with, and what happened.
type StepError = (u8, String);

fn step_no_quota(why: String) -> StepError {
    (STEP_NO_QUOTA, format!("the quota cannot be set: {why}"))
}

/// Ends the step unless the open directory is empty: what was in it before
/// it has the project would count for nobody.
fn refuse_files(dir: &OwnedFd) -> Result<(), StepError> {
    match files::is_empty(dir) {
        Ok(true) => Ok(()),
        Ok(false) => Err((STEP_NOT_EMPTY, "the volume is not empty".to_owned())),
        Err(e) => Err((1, e.to_string())),
    }
}

/// Whether only the volume's own directory is counted for `project`, which
/// it has. More is of another volume, or of files that left one. Nothing at
/// all means that the count says nothing about who has a project.
fn is_alone(tools: &QuotaTools, device: &Path, project: u32) -> Result<bool, StepError> {
    match tools.usage(device, project).map_err(step_no_quota)?.used.1 {
        OWN_INODES => Ok(true),
        0 => Err(step_no_quota(format!(
            "the file system does not count the directory for project {project}"
        ))),
        _ => Ok(false),
    }
}

/// Gives the open, empty directory a project of its own and the limit; it
/// had `before`. A failure leaves it as it was, or says that it could not.
fn give_project(
    tools: &QuotaTools,
    dir: &OwnedFd,
    new: &NewProject,
    before: Attributes,
) -> Result<(), StepError> {
    let start = Instant::now();
    let (work, undo) = (
        tools.within(start, STEP_WORK),
        tools.within(start, STEP_ALL),
    );
    refuse_files(dir)?;
    let device = work.device(dir).map_err(step_no_quota)?;
    for _ in 0..MAX_PROJECT_TRIES {
        let report = work.report(&device).map_err(step_no_quota)?;
        let project = new.choose(&report).map_err(|without| {
            (
                STEP_NO_PROJECT,
                format!(
                    "every id of `storage.project_ids` is in use, {without} of them without a \
                     volume that was found: files that left a volume, or are none of ours"
                ),
            )
        })?;
        let had = report.get(&project).copied().unwrap_or_default().limits;
        let stays = |why: &str, e: String| {
            step_no_quota(format!(
                "{why}; what was set of project {project} stays: {e}"
            ))
        };
        // For when the volume has not the project, or not any more: what is
        // counted for it then is another's, who took it since the report. It
        // keeps the limit it had, and the next id is tried.
        let give_back = |usage: Usage| -> Result<bool, String> {
            let taken = usage.used != (0, 0);
            if taken {
                undo.limit(&device, project, had)?;
            }
            Ok(taken)
        };
        // The limit before the project: the directory never has a project
        // without a limit. The quota itself comes last.
        let usage = match work.limit(&device, project, (0, PENDING)) {
            Ok(usage) => usage,
            Err(why) => {
                undo.undo(dir, &device, project, before)
                    .map_err(|e| stays(&why, e))?;
                return Err(step_no_quota(why));
            }
        };
        if give_back(usage).map_err(|e| stays("it is another's", e))? {
            continue;
        }
        let wanted = Attributes {
            project_id: project,
            inherit: true,
        };
        if let Err(why) = work.assign(dir, wanted) {
            // Also when the limit is used up: by another, then.
            let taken = undo
                .undo(dir, &device, project, before)
                .and_then(|()| undo.usage(&device, project))
                .and_then(give_back)
                .map_err(|e| stays(&why, e))?;
            if taken {
                continue;
            }
            return Err(step_no_quota(why));
        }
        let given = is_alone(&work, &device, project).and_then(|alone| {
            if alone {
                confirm(&work, dir, &device, project, new.bytes)?;
            }
            Ok(alone)
        });
        if let Ok(true) = given {
            return Ok(());
        }
        let undone = undo.undo(dir, &device, project, before);
        match given {
            // Another's too.
            Ok(_) => {
                undone
                    .and_then(|()| undo.usage(&device, project))
                    .and_then(give_back)
                    .map_err(|e| stays("it is another's too", e))?;
            }
            Err((status, why)) => {
                let why = match undone {
                    Ok(()) => why,
                    Err(e) => stays(&why, e).1,
                };
                return Err((status, why));
            }
        }
    }
    Err(step_no_quota(format!(
        "{MAX_PROJECT_TRIES} projects were each given to something else at the same moment"
    )))
}

/// Gives the project the limit of the quota, once the volume is seen to be
/// empty with it. What is made from then on counts, and the file system
/// lets nothing that does not count be moved or linked into it.
fn confirm(
    tools: &QuotaTools,
    dir: &OwnedFd,
    device: &Path,
    project: u32,
    bytes: u64,
) -> Result<(), StepError> {
    refuse_files(dir)?;
    tools
        .limit(device, project, hard_limits(bytes))
        .map(|_| ())
        .map_err(step_no_quota)
}

/// Sets the quota of a volume of a `podman` entry, or undoes that. Its owner
/// and its mode are looked at and stay as they are.
fn podman_step(step: &StepPodman, tools: &QuotaTools) -> Result<(), StepError> {
    let failed = |e: FileError| (1, e.to_string());
    let id = step.volume_id.to_string();
    let mut dir = files::open_root(&step.root).map_err(failed)?;
    for part in [PODMAN_DIR, &step.backend, &id] {
        dir = files::open_dir_here(&dir, OsStr::new(part))
            .map_err(failed)?
            .ok_or_else(|| (1, format!("`{part}` is a mount of its own")))?;
    }
    let stat = files::stat_fd(&dir).map_err(failed)?;
    if (stat.st_dev, stat.st_ino, stat.st_uid, stat.st_gid)
        != (step.device, step.inode, step.uid, step.gid)
        || stat.st_mode & 0o7777 != VOLUME_MODE
    {
        return Err((
            1,
            "the directory of the step is not the one the helper opened".to_owned(),
        ));
    }
    let tools = tools.within(Instant::now(), STEP_ALL);
    match &step.work {
        PodmanWork::Quota {
            quota: StepQuota::New(new),
            before,
        } => give_project(&tools, &dir, new, *before),
        PodmanWork::Quota {
            quota: StepQuota::Change { project_id, bytes },
            ..
        } => {
            let project = *project_id;
            let own = Attributes {
                project_id: project,
                inherit: true,
            };
            if tools.own_attributes(&dir).map_err(step_no_quota)? != own {
                return Err((
                    1,
                    "the directory of the step has another project".to_owned(),
                ));
            }
            let device = tools.device(&dir).map_err(step_no_quota)?;
            let limits = tools.usage(&device, project).map_err(step_no_quota)?.limits;
            if limits.1 >= QUOTA_MIN_INODES {
                return tools
                    .limit(&device, project, hard_limits(*bytes))
                    .map(|_| ())
                    .map_err(step_no_quota);
            }
            if limits != (0, PENDING) {
                return Err(step_no_quota(format!(
                    "the limit of project {project} was changed or lost outside the helper: it is \
                     {} KiB and {} files now, and no quota has less than {QUOTA_MIN_INODES} \
                     files. An administrator can check what has the project and set a limit \
                     again (`setquota -P {project} 0 <KiB> 0 <files> {}`); then ask again",
                    limits.0,
                    limits.1,
                    device.display()
                )));
            }
            // The step that gave the project did not come to its end.
            if !is_alone(&tools, &device, project)? {
                return Err(step_no_quota(format!("project {project} is another's too")));
            }
            confirm(&tools, &dir, &device, project, *bytes)
        }
        PodmanWork::Undo {
            before,
            first,
            last,
        } => {
            let now = tools.own_attributes(&dir).map_err(step_no_quota)?;
            if now == *before {
                return Ok(());
            }
            tools.assign(&dir, *before).map_err(step_no_quota)?;
            if !(first..=last).contains(&&now.project_id) {
                return Ok(());
            }
            let device = tools.device(&dir).map_err(step_no_quota)?;
            tools.lift(&device, now.project_id).map_err(step_no_quota)
        }
    }
}

/// Does one step; see [`Step`]. Fails with the status to exit with and
/// what happened.
pub fn run_step(json: &str, tools: &QuotaTools) -> Result<(), (u8, String)> {
    let failed = |e: FileError| (1, e.to_string());
    let step: Step =
        serde_json::from_str(json).map_err(|e| (1, format!("the step cannot be read: {e}")))?;
    let same = |dir: &OwnedFd, device: u64, inode: u64| {
        let stat = files::stat_fd(dir).map_err(failed)?;
        if (stat.st_dev, stat.st_ino) != (device, inode) || stat.st_uid != 0 {
            return Err((
                1,
                "the directory of the step is not the one the helper opened".to_owned(),
            ));
        }
        Ok(())
    };
    let step = match step {
        Step::Volume(step) => step,
        Step::Podman(step) => return podman_step(&step, tools),
        Step::Release(step) => {
            let root = files::open_root(&step.root).map_err(failed)?;
            same(&root, step.device, step.inode)?;
            let tools = tools.within(Instant::now(), STEP_ALL);
            return tools
                .device(&root)
                .and_then(|device| tools.lift(&device, step.project_id))
                .map_err(step_no_quota);
        }
    };
    let name = OsString::from(step.volume_id.to_string());
    let root = files::open_root(&step.root).map_err(failed)?;
    let dir = files::open_dir(&root, &name).map_err(failed)?;
    same(&dir, step.device, step.inode)?;
    match &step.quota {
        None => {}
        Some(StepQuota::New(new)) => {
            let before = tools.own_attributes(&dir).map_err(step_no_quota)?;
            give_project(tools, &dir, new, before)?;
        }
        Some(StepQuota::Change { project_id, bytes }) => {
            let tools = tools.within(Instant::now(), STEP_ALL);
            tools
                .device(&dir)
                .and_then(|device| tools.limit(&device, *project_id, hard_limits(*bytes)))
                .map_err(step_no_quota)?;
        }
    }
    // Last: the owner and the mode are what makes it a volume, so a step
    // that ends before this leaves none.
    if let Some(gid) = step.gid {
        files::give_volume(&dir, &name, gid).map_err(failed)?;
    }
    Ok(())
}

/// The directory `<volumes_dir>`, opened part by part: from the data
/// directory when it lies inside, else from `/`. No link is followed, so
/// nobody who can write to one of its parents chooses another directory.
/// `None` when it is not there and `create` is false.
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
        Err(_) => files::open_root(Path::new("/")).and_then(|mut dir| {
            for part in lexical(&volumes).iter().skip(1) {
                dir = files::open_dir(&dir, part)?;
            }
            Ok(dir)
        }),
    };
    match opened {
        Ok(dir) => Ok(Some(dir)),
        Err(FileError::NotFound(_)) if !create => Ok(None),
        Err(FileError::NotFound(why)) => Err(FileError::Failed(format!(
            "`storage.volumes_dir` is not there ({why}); make the directory, and name it in \
             `ReadWritePaths=` of openseat-helper.service"
        ))),
        Err(FileError::Refused(why)) => Err(FileError::Refused(format!(
            "`storage.volumes_dir` cannot be used: {why}; name the directory itself, with no \
             link in its path"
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
    let read = || match open_kind_dir(policy, false)? {
        Some(root) => Ok((true, files::entries(&root)?)),
        // Not made, or not mounted yet: no record is taken for a left one.
        None => Ok((false, Vec::new())),
    };
    let (has_directory, entries) = match read() {
        Ok(entries) => entries,
        Err::<_, FileError>(e) => {
            return vec![format!("the groups of volumes are not written again: {e}")];
        }
    };
    let held = entries.iter().map(|(_, stat)| stat.st_gid).collect();
    let mut problems = Vec::new();
    if has_directory && let Err(e) = drop_stale_groups(policy, &held) {
        problems.push(format!("the groups of removed volumes stay: {e}"));
    }
    // An error here is also reported for the accounts of spaces.
    let dynamic = ids::dynamic_ids(&policy.dynamic_uid_dir).unwrap_or_default();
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

/// Removes the group records of this prefix that no volume and no process
/// holds, as a helper that was killed leaves them: a small range would run
/// out of groups until the next reboot. `held` are the groups of the
/// directories. Call with the lock on the accounts held.
fn drop_stale_groups(policy: &Policy, held: &BTreeSet<u32>) -> Result<(), String> {
    let prefix = policy.layout.prefix();
    let left: Vec<u32> = users::volume_groups(&policy.userdb, prefix)
        .into_iter()
        .filter(|gid| !held.contains(gid))
        .collect();
    if left.is_empty() {
        return Ok(());
    }
    let processes = policy.processes()?;
    for gid in left {
        if processes.holder(gid).is_none() {
            users::remove_volume_group(&policy.userdb, prefix, gid);
        }
    }
    Ok(())
}

fn unknown(id: VolumeId, why: &str) -> Refusal {
    Refusal::new(
        HelperErrorCode::VolumeUnknown,
        format!("volume {id} is not one this helper made: {why}"),
    )
}

/// How much of the directories of `podman` entries is still looked at.
struct Budget {
    tools: QuotaTools,
    names: usize,
}

/// What of a `podman` entry was not looked at.
#[derive(Default)]
struct Missed {
    /// The first reason.
    why: Option<String>,
    /// Whether a project of this file system may be among it.
    unknown: bool,
}

impl Missed {
    fn unknown(&mut self, why: String) {
        self.why.get_or_insert(why);
        self.unknown = true;
    }

    /// Adds a directory that is a mount (`Ok`), is gone, or cannot be read.
    fn add(&mut self, looked: files::Result<()>) {
        match looked {
            Ok(()) => {
                self.why
                    .get_or_insert("there is a mount of its own".to_owned());
            }
            Err(FileError::NotFound(_)) => {}
            Err(e) => self.unknown(e.to_string()),
        }
    }
}

fn many(limit: usize) -> String {
    format!("there are {limit} names or more")
}

fn no_quota(why: impl std::fmt::Display) -> Refusal {
    Refusal::new(
        HelperErrorCode::VolumeQuotaUnavailable,
        format!("a project quota cannot be set in `storage.volumes_dir`: {why}"),
    )
}

const NO_PROJECT_IDS: &str = "`storage.project_ids` is not set; choose a range no project uses, \
                              for example [500000, 500999]";

const PROJECTS_IN_USE: &str = "every id of `storage.project_ids` is in use; widen the range or \
                               remove volumes";

fn not_empty(id: VolumeId) -> Refusal {
    Refusal::refused(format!(
        "volume {id} holds files and has no quota that the file system enforces, so the files \
         would not count; only an empty volume gets one"
    ))
}

/// A `podman` entry of the helper's own configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PodmanEntry {
    pub name: String,
    /// The user that runs Podman: id 0 of the containers.
    pub runtime_user: String,
    /// The container-side ids of spaces and of builds, first and last. No
    /// volume has one of them as its group.
    pub other_ids: [(u32, u32); 2],
    /// The container-side ids of volumes' groups, first and last, as the
    /// Hub takes them (`PodmanConfig::volume_group_ids`); `None` when the
    /// Hub has no volumes on this entry, and then none is one here.
    pub volume_gids: Option<(u32, u32)>,
}

/// The host's ids of a `podman` entry.
struct PodmanIds {
    /// The runtime user's, who owns what the maintenance container makes.
    uid: u32,
    /// The host's id of container id 1.
    first: u32,
    other_ids: [(u32, u32); 2],
    volume_gids: Option<(u32, u32)>,
}

impl PodmanIds {
    /// Whether the host's group `gid` is one of the entry's mapping that a
    /// volume can have.
    fn is_volume_group(&self, gid: u32) -> bool {
        use openseat_types::podman::{NOBODY_UID, RESERVED_UIDS_BELOW, SUBID_COUNT};
        let Some(inside) = gid.checked_sub(self.first).and_then(|n| n.checked_add(1)) else {
            return false;
        };
        self.volume_gids
            .is_some_and(|(first, last)| (first..=last).contains(&inside))
            && (RESERVED_UIDS_BELOW..SUBID_COUNT).contains(&inside)
            && inside != NOBODY_UID
            && !self
                .other_ids
                .iter()
                .any(|(first, last)| (first..=last).contains(&&inside))
    }
}

/// The first of the subordinate ids of the user in `/etc/subgid`: the
/// set-up gives it exactly one range of 65,536.
fn subordinate(subgid: &str, name: &str, uid: u32) -> Option<u32> {
    let uid = uid.to_string();
    let mut ranges = subgid.lines().filter_map(|line| {
        let (user, range) = line.trim().split_once(':')?;
        (user == name || user == uid).then_some(range)
    });
    let (Some(range), None) = (ranges.next(), ranges.next()) else {
        return None;
    };
    let (first, count) = range.split_once(':')?;
    let first: u32 = first.parse().ok()?;
    let count: u32 = count.parse().ok()?;
    (first != 0
        && count == openseat_types::podman::SUBID_COUNT
        && first.checked_add(count - 1).is_some())
    .then_some(first)
}

impl Policy {
    /// The host's ids of the entry, as the host's files have them now: the
    /// set-up may have been run since the helper started.
    fn podman_ids(&self, entry: &PodmanEntry) -> Result<PodmanIds, String> {
        let read = |path: &Path| {
            std::fs::read_to_string(path)
                .map_err(|e| format!("`{}` cannot be read: {e}", path.display()))
        };
        let user = &entry.runtime_user;
        let accounts = Accounts::parse(&read(&self.passwd)?, "");
        let uid = match accounts.user(user) {
            Some((uid, _)) if uid != 0 => uid,
            _ => return Err(format!("there is no user `{user}` that could run Podman")),
        };
        let first = subordinate(&read(&self.subgid)?, user, uid).ok_or_else(|| {
            format!(
                "the user `{user}` has not one range of 65536 ids in `{}`; the set-up of Podman \
                 makes it",
                self.subgid.display()
            )
        })?;
        Ok(PodmanIds {
            uid,
            first,
            other_ids: entry.other_ids,
            volume_gids: entry.volume_gids,
        })
    }
}

/// The volumes of the `systemd` kind of one helper.
pub struct Volumes<'a> {
    helper: &'a Helper,
    /// `<volumes_dir>/systemd`, or nothing where no volume was made yet.
    root: Option<OwnedFd>,
}

impl Helper {
    /// What the log says at the start of the helper, where volumes have hard
    /// quotas, of units that an earlier helper started: they go on without
    /// the filter of `project_filter` (GX-29), of whichever space they are.
    pub fn units_without_the_project_filter(&self) -> Vec<String> {
        const NAMED: usize = 10;
        if self.policy.project_ids.is_none() {
            return Vec::new();
        }
        let records = match self.systemd.every_unit() {
            Ok(records) => records,
            Err(e) => return vec![format!("the units of an earlier helper are not known: {e}")],
        };
        let (first, last) = self.policy.uid_range;
        let left: Vec<&str> = records
            .iter()
            .filter(|r| !r.keeps_projects && r.info.state != UnitState::Failed)
            .filter(|r| r.uid.is_some_and(|uid| (first..=last).contains(&uid)))
            .map(|r| r.info.unit.as_str())
            .collect();
        if left.is_empty() {
            return Vec::new();
        }
        let named = left[..left.len().min(NAMED)].join("`, `");
        vec![format!(
            "{} unit(s) were started by an earlier version of the helper, and their programs \
             could leave the hard quota of a volume; restart the instances of their spaces and \
             let their runs end: `{named}`",
            left.len()
        )]
    }

    /// The volumes, to look at or to change those that are there.
    pub fn volumes(&self) -> Done<Volumes<'_>> {
        Ok(Volumes {
            helper: self,
            root: open_kind_dir(&self.policy, false)?,
        })
    }

    /// Opens the volumes of a start and takes each until the result is
    /// dropped. Their groups get their records, which this node may not
    /// have: another node of a cluster can have made the volume. `user` is
    /// the space's.
    pub(crate) fn volumes_of_start<'a>(
        &'a self,
        user: Owner,
        mounts: &'a [VolumeMount],
    ) -> Done<Vec<StartVolume<'a>>> {
        if mounts.is_empty() {
            return Ok(Vec::new());
        }
        let volumes = self.volumes()?;
        let root = self.policy.layout.volumes_dir().join(KIND_DIR);
        let mut opened = Vec::new();
        let mut hard = false;
        for mount in mounts {
            let id = mount.volume_id;
            let taken = volumes.take_for_start(id)?;
            let (dir, gid) = volumes.open(id)?;
            hard |= self.policy.quota_tools.is_hard(&dir).map_err(|why| {
                Refusal::failed(format!(
                    "whether volume {id} has a hard quota cannot be read, so nothing starts \
                     with it: {why}"
                ))
            })?;
            let _accounts = self.lock_accounts(&format!("writing the group of volume {id}"))?;
            users::ensure_volume_group(&self.policy.userdb, self.policy.layout.prefix(), gid)
                .map_err(Refusal::refused)?;
            opened.push(StartVolume {
                source: root.join(id.to_string()),
                dir,
                gid,
                mount,
                _taken: taken,
            });
        }
        if hard {
            self.refuse_a_way_out_of_a_quota(user)?;
        }
        Ok(opened)
    }

    /// Refuses the start of a unit with a hard quota while a program of the
    /// space could get at its files without the filter of `project_filter`
    /// (GX-29): through a unit that is starting, or as one of a helper from
    /// before the filter.
    fn refuse_a_way_out_of_a_quota(&self, user: Owner) -> Done<()> {
        crate::project_filter::readable_by_others(&self.policy.host.launcher)
            .map_err(Refusal::refused)?;
        // An exited unit counts: what its program started may still run.
        // A failed one does until its control group is seen to be empty:
        // systemd gives up on a process it cannot end.
        let mut left = None;
        for record in self.systemd.every_unit()? {
            if record.uid == Some(user.uid)
                && !record.keeps_projects
                && !(record.info.state == UnitState::Failed
                    && self.has_no_process(&record.info.unit)?)
            {
                left = Some(record);
                break;
            }
        }
        match left {
            None => Ok(()),
            Some(record) => Err(Refusal::refused(format!(
                "the unit `{}` of this space was started by an earlier version of the helper, \
                 and its programs could leave the hard quota of the volume; restart the \
                 space's instances and let its runs end, then ask again",
                record.info.unit
            ))),
        }
    }

    /// Whether the kernel says that the control group of `unit` holds no
    /// process, in itself or beneath. Not when that cannot be told.
    fn has_no_process(&self, unit: &str) -> Done<bool> {
        let Some(group) = self.systemd.control_group(unit)? else {
            // systemd has forgotten the unit, so its group is gone.
            return Ok(true);
        };
        let root = &self.policy.cgroup_dir;
        // Only the unified hierarchy has this file at its top.
        if group.is_empty() || !root.join("cgroup.controllers").exists() {
            return Ok(false);
        }
        let events = root
            .join(group.trim_start_matches('/'))
            .join("cgroup.events");
        Ok(match std::fs::read_to_string(events) {
            Ok(text) => text.lines().any(|line| line == "populated 0"),
            // systemd removes the group of a unit that has ended.
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        })
    }

    /// Ends a unit with volumes whose start failed, and waits until it is
    /// gone: systemd may still be about to run it.
    pub(crate) fn end_failed_start(&self, unit: &str) {
        drop(Ending(&*self.systemd, unit));
    }

    /// Stops the units of steps that a helper before this one left: it was
    /// ended while it waited for them, and what they do now nobody checks.
    /// For the start of the helper, before anything is served. Returns how
    /// many there were.
    pub fn sweep_volume_steps(&self) -> usize {
        let units = match self.systemd.every_unit() {
            Ok(units) => units,
            Err(e) => {
                self.log.write(&Record::new(
                    Event::Failed,
                    format!("left steps of volumes are not looked for: {e}"),
                ));
                return 0;
            }
        };
        let start = self.policy.layout.prefix().kind_start('v');
        let mut stopped = 0;
        for unit in units.into_iter().map(|record| record.info.unit) {
            let is_step = unit
                .strip_prefix(start.as_str())
                .and_then(|rest| rest.strip_suffix(".service"))
                .is_some_and(|id| id.parse::<VolumeId>().is_ok());
            if !is_step {
                continue;
            }
            drop(Ending(&*self.systemd, &unit));
            stopped += 1;
            self.log.write(&Record {
                subject: Some(unit),
                ..Record::new(
                    Event::Done,
                    "stopped a step of a volume left by an earlier helper",
                )
            });
        }
        stopped
    }
}

impl<'a> Volumes<'a> {
    /// Takes the volume for a change. Busy while another request has it.
    fn take(&self, id: VolumeId) -> Done<Taken<'a>> {
        self.take_as(id, Use::Change)
    }

    /// Takes the volume for the start of a unit. Busy while a request
    /// changes it.
    fn take_for_start(&self, id: VolumeId) -> Done<Taken<'a>> {
        self.take_as(id, Use::Starts(1))
    }

    fn take_as(&self, id: VolumeId, wanted: Use) -> Done<Taken<'a>> {
        let work = &self.helper.volume_work;
        let mut busy = lock(&work.busy);
        let now = match (busy.get(&id), wanted) {
            (None, wanted) => wanted,
            (Some(Use::Starts(count)), Use::Starts(_)) => Use::Starts(count + 1),
            _ => {
                return Err(Refusal::new(
                    HelperErrorCode::Busy,
                    format!("another request works on volume {id}; ask again when it is done"),
                ));
            }
        };
        busy.insert(id, now);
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
            true => Some(StepQuota::New(self.new_project(
                &root,
                Some(&root),
                quota,
            )?)),
            false => None,
        };
        let gid = self.free_group(&root, self.root.is_some())?;
        // Until the step is done the directory is root's alone.
        let dir = match files::create_dir(&root, &name, Helper::ROOT, 0o700) {
            Ok(dir) => dir,
            Err(e) => {
                self.forget_group(&root, gid);
                // Another node of a cluster was first.
                return Err(match e {
                    FileError::Refused(_) => exists(),
                    e => e.into(),
                });
            }
        };
        match self.finish(&root, &dir, id, gid, quota) {
            Ok(project_id) => Ok(Made { gid, project_id }),
            Err(mut refusal) => {
                // The step takes back what it gave, unless it was ended.
                let project = files::stat_fd(&dir)
                    .ok()
                    .filter(|_| hard)
                    .and_then(|stat| self.project_of(&root, id, &stat));
                if let Err(e) = files::remove_tree(&root, &name) {
                    refusal
                        .message
                        .push_str(&format!("; what was made of it is still there: {e}"));
                }
                self.forget_group(&root, gid);
                if let Some(project) = project {
                    self.release(&root, id, project);
                }
                Err(refusal)
            }
        }
    }

    /// Makes the empty directory the volume of `gid`, and checks it. Returns
    /// the project it got.
    fn finish(
        &self,
        root: &OwnedFd,
        dir: &OwnedFd,
        id: VolumeId,
        gid: u32,
        quota: Option<StepQuota>,
    ) -> Done<Option<u32>> {
        let hard = quota.is_some();
        self.step_on(dir, id, Some(gid), quota)?;
        if volume_group(&self.helper.policy, &files::stat_fd(dir)?) != Some(gid) {
            return Err(Refusal::failed(format!(
                "the step of volume {id} ended and its directory is not {gid}'s with mode 2770"
            )));
        }
        let project = match hard {
            true => Some(self.given_project(id, dir)?),
            false => None,
        };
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
        // `restore-accounts` in another process may have taken the record,
        // written before the directory was there, for one that was left.
        let policy = &self.helper.policy;
        let _accounts = self
            .helper
            .lock_accounts(&format!("writing the group of volume group {gid}"))?;
        users::ensure_volume_group(&policy.userdb, policy.layout.prefix(), gid)
            .map_err(Refusal::failed)?;
        Ok(project)
    }

    /// The project the step gave the open directory: read by the helper
    /// itself, whatever the step said.
    fn given_project(&self, id: VolumeId, dir: &OwnedFd) -> Done<u32> {
        let policy = &self.helper.policy;
        let own = policy.quota_tools.own_attributes(dir).map_err(no_quota)?;
        if own.inherit && policy.is_volume_project(own.project_id) {
            return Ok(own.project_id);
        }
        Err(no_quota(format!(
            "the step of volume {id} ended and its directory has no project of \
             `storage.project_ids`"
        )))
    }

    /// Sets another quota on a volume that has a project quota.
    pub fn resize(&self, id: VolumeId, quota: u64) -> Done<()> {
        let _taken = self.take(id)?;
        let (dir, _) = self.open(id)?;
        let policy = &self.helper.policy;
        policy.quota_tools.device(&dir).map_err(no_quota)?;
        let project = policy
            .quota_tools
            .projects(&dir, &["."])
            .map_err(no_quota)?
            .into_iter()
            .find(|project| policy.is_volume_project(*project))
            .ok_or_else(|| {
                no_quota(format!(
                    "volume {id} has no project id of `storage.project_ids`, so its quota is \
                     only measured"
                ))
            })?;
        self.step_on(
            &dir,
            id,
            None,
            Some(StepQuota::Change {
                project_id: project,
                bytes: quota,
            }),
        )
    }

    /// Counts what a volume holds. One measure at a time. `stop` is asked
    /// before each entry, and ends it: the caller has gone. It also ends
    /// after [`VolumeLimits::walk`].
    pub fn measure(&self, id: VolumeId, stop: &dyn Fn() -> bool) -> Done<Measured> {
        let Ok(_measuring) = self.helper.volume_work.measuring.try_lock() else {
            return Err(Refusal::new(
                HelperErrorCode::Busy,
                "another volume is being measured; ask again when it is done",
            ));
        };
        let (dir, gid) = self.open(id)?;
        let limits = self.helper.policy.volume_limits;
        measure_tree(dir, gid, limits.linked, &until(limits.walk, stop))
    }

    /// Removes a volume with everything in it, or what a failure left of
    /// one, its group record and the limit of its project. Says whether
    /// there was one. Busy while a process holds the volume's group: it
    /// uses the volume. `stop` and [`VolumeLimits::walk`] end it as they
    /// end a measure; a later removal goes on from there.
    pub fn remove(&self, id: VolumeId, stop: &dyn Fn() -> bool) -> Done<bool> {
        let _taken = self.take(id)?;
        let Some(root) = &self.root else {
            return Ok(false);
        };
        let name = OsString::from(id.to_string());
        let Some(stat) = files::stat_at(root, &name)? else {
            return Ok(false);
        };
        let policy = &self.helper.policy;
        let gid = volume_group(policy, &stat);
        if let Some(gid) = gid
            && let Some((pid, place)) = self.helper.processes()?.holder(gid)
        {
            let place = match place {
                ids::Place::Unit(unit) => format!("in `{unit}`"),
                _ => "in no unit".to_owned(),
            };
            return Err(Refusal::new(
                HelperErrorCode::Busy,
                format!(
                    "process {pid} ({place}) holds group {gid} of volume {id}; stop what uses \
                     the volume and ask again"
                ),
            ));
        }
        let project = self.project_of(root, id, &stat);
        let until = until(policy.volume_limits.walk, stop);
        if let Some(removal) = files::remove_tree_until(root, &name, &until)? {
            self.helper.note_removal(&format!("volume {id}"), &removal);
        }
        // Last: while the directory is there its group is the volume's. And
        // while no volume is made: one made since the directory went may
        // have been given the group, and its record is not this removal's.
        let _making = lock(&self.helper.volume_work.making);
        if let Some(gid) = gid {
            self.forget_group(root, gid);
        }
        if let Some(project) = project {
            self.release(root, id, project);
        }
        Ok(true)
    }

    /// The project of a volume that is there, when it is one of the range.
    /// One that cannot be read is logged: its limit stays then, and is set
    /// anew when the project is given again.
    fn project_of(&self, root: &OwnedFd, id: VolumeId, stat: &Stat) -> Option<u32> {
        let policy = &self.helper.policy;
        policy.project_ids?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
            || policy.quota_tools.device(root).is_err()
        {
            return None;
        }
        match policy.quota_tools.projects(root, &[&id.to_string()]) {
            Ok(found) => found
                .into_iter()
                .find(|project| policy.is_volume_project(*project)),
            Err(why) => {
                self.note_failed(format!("the project of volume {id} is not known: {why}"));
                None
            }
        }
    }

    /// Takes the limit of `project` away, through a step, unless a volume
    /// has it. A failure is logged and is not the caller's: the limit is
    /// set anew before the project is given to another volume. Call while
    /// no volume is made.
    fn release(&self, root: &OwnedFd, id: VolumeId, project: u32) {
        let released = || -> Done<()> {
            if self.used_projects(Some(root), None)?.contains(&project) {
                return Ok(());
            }
            let stat = files::stat_fd(root)?;
            self.step(
                id,
                &Step::Release(StepRelease {
                    root: self.helper.policy.layout.volumes_dir().join(KIND_DIR),
                    device: stat.st_dev,
                    inode: stat.st_ino,
                    project_id: project,
                }),
            )
        };
        if let Err(refusal) = released() {
            self.note_failed(format!(
                "the limit of project {project}, of removed volume {id}, stays: {}",
                refusal.message
            ));
        }
    }

    fn note_failed(&self, message: String) {
        self.helper.log.write(&Record::new(Event::Failed, message));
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

    /// Sets the quota of a volume of the `podman` entry `backend` (DL-17),
    /// the first or another one. Refused for a volume that has no project
    /// yet and is not empty: what is in it would not count.
    pub fn quota_of(&self, backend: &str, id: VolumeId, quota: u64) -> Done<()> {
        let policy = &self.helper.policy;
        let Some(entry) = policy.podman_backends.iter().find(|b| b.name == backend) else {
            return Err(Refusal::new(
                HelperErrorCode::VolumeUnknown,
                format!("the configuration has no `podman` backend `{backend}`"),
            ));
        };
        let _taken = self.take(id)?;
        let (dir, stat) = self.open_podman(entry, id)?;
        let tools = &policy.quota_tools;
        tools.device(&dir).map_err(no_quota)?;
        let Some((first, last)) = policy.project_ids else {
            return Err(no_quota(NO_PROJECT_IDS));
        };
        let _making = lock(&self.helper.volume_work.making);
        let before = tools.own_attributes(&dir).map_err(no_quota)?;
        let run = |work| {
            self.step(
                id,
                &Step::Podman(StepPodman {
                    root: policy.layout.volumes_dir(),
                    backend: backend.to_owned(),
                    volume_id: id,
                    device: stat.st_dev,
                    inode: stat.st_ino,
                    uid: stat.st_uid,
                    gid: stat.st_gid,
                    work,
                }),
            )
        };
        // Without the flag what is made in it does not count: a step that
        // was ended in between left it so.
        if before.inherit && policy.is_volume_project(before.project_id) {
            // Whoever owns the directory may give it any project: the limit
            // of another volume is not changed through it.
            let others = self.used_projects(
                self.root.as_ref(),
                Some((backend, (stat.st_dev, stat.st_ino))),
            )?;
            if others.contains(&before.project_id) {
                return Err(Refusal::refused(format!(
                    "the project id of volume {id} is not its own, so its quota is not changed; \
                     make a new volume and move the files"
                )));
            }
            run(PodmanWork::Quota {
                quota: StepQuota::Change {
                    project_id: before.project_id,
                    bytes: quota,
                },
                before,
            })?;
            return self.given_project(id, &dir).map(|_| ());
        }
        // The step asks this too, and that is what counts.
        if !files::is_empty(&dir)? {
            return Err(not_empty(id));
        }
        let new = self.new_project(&dir, self.root.as_ref(), quota)?;
        let given = run(PodmanWork::Quota {
            quota: StepQuota::New(new),
            before,
        });
        if given.is_err() && tools.own_attributes(&dir).ok() != Some(before) {
            // It was ended before it could take back what it gave. Should
            // this not work either, the limit still says that the quota was
            // never set (`PENDING`).
            if let Err(refusal) = run(PodmanWork::Undo {
                before,
                first,
                last,
            }) {
                self.note_failed(format!(
                    "volume {id} keeps the project of a step that failed: {}",
                    refusal.message
                ));
            }
        }
        given?;
        self.given_project(id, &dir).map(|_| ())
    }

    /// The volume `id` of the `podman` entry, open: a directory of the
    /// entry's runtime user and of a group that is a volume's in its
    /// mapping, mode 2770, in a directory only that user can write to. With
    /// what it was when that was looked at. What
    /// else is there is for the log: it is not the Hub's to see.
    fn open_podman(&self, entry: &PodmanEntry, id: VolumeId) -> Done<(OwnedFd, Stat)> {
        let policy = &self.helper.policy;
        let ids = policy.podman_ids(entry).map_err(Refusal::refused)?;
        let mount = |place: &str| {
            no_quota(format!(
                "`{place}` in it is a mount of its own, and only `storage.volumes_dir` itself may \
                 be one"
            ))
        };
        let opened = || -> files::Result<Done<(OwnedFd, Stat)>> {
            let not = |what: &str| FileError::Refused(what.to_owned());
            let volumes = open_volumes_dir(policy, false)?
                .ok_or_else(|| not("there is no `storage.volumes_dir`"))?;
            let Some(podman) = files::open_dir_here(&volumes, OsStr::new(PODMAN_DIR))? else {
                return Ok(Err(mount(PODMAN_DIR)));
            };
            let Some(around) = files::open_dir_here(&podman, OsStr::new(&entry.name))? else {
                return Ok(Err(mount(&format!("{PODMAN_DIR}/{}", entry.name))));
            };
            let stat = files::stat_fd(&around)?;
            if stat.st_uid != ids.uid || stat.st_mode & 0o022 != 0 {
                return Err(not("the directory of the backend is not its user's alone"));
            }
            let dir = files::open_dir_here(&around, OsStr::new(&id.to_string()))?
                .ok_or_else(|| not("the directory is a mount of its own"))?;
            let stat = files::stat_fd(&dir)?;
            if stat.st_uid != ids.uid || !ids.is_volume_group(stat.st_gid) {
                return Err(not("the directory is not of the ids of the backend"));
            }
            if stat.st_mode & 0o7777 != VOLUME_MODE {
                return Err(not("the directory has not mode 2770"));
            }
            Ok(Ok((dir, stat)))
        };
        opened().unwrap_or_else(|e| {
            Err(match e {
                FileError::NotFound(why) | FileError::Refused(why) => {
                    self.note_failed(format!(
                        "volume {id} of backend `{}` is unknown: {why}",
                        entry.name
                    ));
                    Refusal::new(
                        HelperErrorCode::VolumeUnknown,
                        format!(
                            "backend `{}` has no volume {id}: a volume is a directory of the \
                         backend's own ids with mode 2770",
                            entry.name
                        ),
                    )
                }
                e => e.into(),
            })
        })
    }

    /// The lowest group of `isolation.volume_gids` that nothing uses: no
    /// volume, no process (as its group or a supplementary one), no
    /// dynamic user, no record and no account or group of the host. Its
    /// record is written, which keeps it. `was_there`: whether the directory
    /// of volumes was there before this request. One it made itself says
    /// nothing about the volumes there are: the file system that holds them
    /// may not be mounted, so no record is taken for a left one.
    fn free_group(&self, root: &OwnedFd, was_there: bool) -> Done<u32> {
        let policy = &self.helper.policy;
        let mut used: BTreeSet<u32> = files::entries(root)?
            .iter()
            .map(|(_, stat)| stat.st_gid)
            .collect();
        if was_there {
            let _accounts = self
                .helper
                .lock_accounts("removing the groups of removed volumes")?;
            drop_stale_groups(policy, &used).map_err(Refusal::refused)?;
        }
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

    /// Removes the record of a group whose volume is gone, unless a volume
    /// has it (one of another node, or one made since). Also when the lock
    /// on the accounts stays held: that is logged. Call while no volume is
    /// made.
    fn forget_group(&self, root: &OwnedFd, gid: u32) {
        let policy = &self.helper.policy;
        match files::entries(root) {
            Ok(entries) => {
                if entries
                    .iter()
                    .any(|(_, stat)| volume_group(policy, stat) == Some(gid))
                {
                    return;
                }
            }
            Err(e) => {
                self.note_failed(format!("the record of volume group {gid} stays: {e}"));
                return;
            }
        }
        let _accounts = self
            .helper
            .lock_accounts(&format!("removing the group of volume group {gid}"))
            .unwrap_or_else(|refusal| {
                self.note_failed(refusal.message);
                None
            });
        users::remove_volume_group(&policy.userdb, policy.layout.prefix(), gid);
    }

    /// What a step needs to give a project of `storage.project_ids`. `dir` is
    /// any directory of the file system, `root` that of this kind's volumes.
    /// Call while no other volume is made.
    fn new_project(&self, dir: &OwnedFd, root: Option<&OwnedFd>, bytes: u64) -> Done<NewProject> {
        let policy = &self.helper.policy;
        let Some((first, last)) = policy.project_ids else {
            return Err(no_quota(NO_PROJECT_IDS));
        };
        policy.quota_tools.device(dir).map_err(no_quota)?;
        let mut taken: Vec<(u32, u32)> = Vec::new();
        for project in self.used_projects(root, None)?.range(first..=last) {
            match taken.last_mut() {
                Some((_, end)) if *end + 1 == *project => *end = *project,
                _ => taken.push((*project, *project)),
            }
        }
        Ok(NewProject {
            first,
            last,
            taken,
            bytes,
        })
    }

    /// The project ids of the volumes of `volumes_dir`: of every one of this
    /// kind, and of those of `podman/<backend>/<volume>` that are found.
    ///
    /// `change` is the volume whose quota is to be changed, by its backend and
    /// by its device and inode, for it can have another name by now. It is
    /// left out itself. Its limit would be another volume's if that had the
    /// same project, so every other backend must be read whole.
    fn used_projects(
        &self,
        root: Option<&OwnedFd>,
        change: Option<(&str, (u64, u64))>,
    ) -> Done<BTreeSet<u32>> {
        let policy = &self.helper.policy;
        let mut used = BTreeSet::new();
        if let Some(root) = root {
            let entries = files::entries(root)?;
            let volumes: Vec<&str> = entries
                .iter()
                .filter(|(_, stat)| FileType::from_raw_mode(stat.st_mode) == FileType::Directory)
                .filter_map(|(name, _)| volume_name(name))
                .collect();
            // What is wrong with another volume is for the log.
            used = policy.quota_tools.projects(root, &volumes).map_err(|why| {
                self.note_failed(format!("the projects of the volumes are not known: {why}"));
                no_quota("the project ids in use cannot be read; the helper's log says why")
            })?;
        }
        if let Some(volumes) = open_volumes_dir(policy, false)?
            && !self.podman_projects(&volumes, change, &mut used)
            && change.is_some()
        {
            return Err(no_quota(
                "the volumes of another `podman` backend could not all be read, and one of them may \
                 have the project of this one, so the quota is not changed; the helper's log says \
                 which and why",
            ));
        }
        Ok(used)
    }

    /// Adds the projects of the volumes of `podman` entries, as many as are
    /// found in time ([`VolumeLimits::scan`]). Others choose what is there:
    /// links, file systems that never answer, any number of names. So each
    /// is opened without entering another file system, and what is asked is
    /// asked of the open directory. What was left out is for the log.
    ///
    /// Returns whether every backend but that of `change` was read whole. A
    /// mount does not count: another file system has projects of its own.
    /// For a new project it does not matter: the file system refuses what is
    /// missed here ([`NewProject::choose`]).
    fn podman_projects(
        &self,
        volumes: &OwnedFd,
        change: Option<(&str, (u64, u64))>,
        used: &mut BTreeSet<u32>,
    ) -> bool {
        let limits = self.helper.policy.volume_limits;
        let note = |place: &str, why: String| {
            self.note_failed(format!(
                "volumes of `{place}` were not looked at for their projects: {why}"
            ));
        };
        let looked = files::open_dir_here(volumes, OsStr::new(PODMAN_DIR)).and_then(|podman| {
            let Some(podman) = podman else {
                return Ok(None);
            };
            let names = files::names(podman.as_fd(), limits.scanned)?;
            Ok(Some((podman, names)))
        });
        let (podman, mut backends) = match looked {
            Ok(Some(looked)) => looked,
            Ok(None) => {
                note(PODMAN_DIR, "it is a mount of its own".to_owned());
                return true;
            }
            Err(FileError::NotFound(_)) => return true,
            Err(e) => {
                note(PODMAN_DIR, e.to_string());
                return false;
            }
        };
        let mut whole = backends.len() < limits.scanned;
        if !whole {
            note(PODMAN_DIR, many(limits.scanned));
        }
        let is_own = |name: &OsStr| change.is_some_and(|(own, _)| name == own);
        // The volume's own comes last.
        backends.sort_by_key(|name| is_own(name));
        let budget = || Budget {
            tools: self
                .helper
                .policy
                .quota_tools
                .within(Instant::now(), limits.scan),
            names: limits.scanned,
        };
        let mut left = budget();
        for backend in backends {
            if change.is_some() {
                left = budget();
            }
            let mut missed = Missed::default();
            let besides = change.map(|(_, own)| own);
            self.backend_projects(&podman, &backend, besides, &mut left, used, &mut missed);
            whole &= !missed.unknown || is_own(&backend);
            if let Some(why) = missed.why {
                note(&format!("{PODMAN_DIR}/{}", backend.to_string_lossy()), why);
            }
        }
        whole
    }

    /// Adds the projects of the volumes of one `podman` entry.
    fn backend_projects(
        &self,
        podman: &OwnedFd,
        backend: &OsStr,
        besides: Option<(u64, u64)>,
        left: &mut Budget,
        used: &mut BTreeSet<u32>,
        missed: &mut Missed,
    ) {
        let around = match files::open_dir_here(podman, backend) {
            Ok(Some(around)) => around,
            other => return missed.add(other.map(|_| ())),
        };
        let names = match files::names(around.as_fd(), left.names) {
            // It gives one name at least.
            Ok(names) if names.len() < left.names => names,
            Ok(names) => {
                missed.unknown(many(self.helper.policy.volume_limits.scanned));
                names
            }
            Err(e) => return missed.add(Err(e)),
        };
        left.names = left.names.saturating_sub(names.len());
        for name in names.iter().filter(|name| volume_name(name).is_some()) {
            // The time is over.
            if let Err(why) = left.tools.wait() {
                return missed.unknown(why);
            }
            let dir = match files::open_dir_here(&around, name) {
                Ok(Some(dir)) => dir,
                other => {
                    missed.add(other.map(|_| ()));
                    continue;
                }
            };
            match files::stat_fd(&dir) {
                Ok(stat) if besides == Some((stat.st_dev, stat.st_ino)) => continue,
                Ok(_) => {}
                Err(e) => {
                    missed.add(Err(e));
                    continue;
                }
            }
            match left.tools.own_attributes(&dir) {
                Ok(own) => {
                    used.insert(own.project_id);
                }
                Err(why) => missed.unknown(why),
            }
        }
    }

    /// Runs `volume-step` on the open directory of a volume.
    fn step_on(
        &self,
        dir: &OwnedFd,
        id: VolumeId,
        gid: Option<u32>,
        quota: Option<StepQuota>,
    ) -> Done<()> {
        self.step(id, &self.volume_step(dir, id, gid, quota)?)
    }

    fn volume_step(
        &self,
        dir: &OwnedFd,
        id: VolumeId,
        gid: Option<u32>,
        quota: Option<StepQuota>,
    ) -> Done<Step> {
        let stat = files::stat_fd(dir)?;
        Ok(Step::Volume(StepVolume {
            root: self.helper.policy.layout.volumes_dir().join(KIND_DIR),
            volume_id: id,
            device: stat.st_dev,
            inode: stat.st_ino,
            gid,
            quota,
        }))
    }

    /// Runs one step in a unit of its own and waits for its end. However
    /// this ends, the unit is stopped and gone, or was given the time to:
    /// what the caller undoes next, no step does again.
    fn step(&self, id: VolumeId, step: &Step) -> Done<()> {
        let policy = &self.helper.policy;
        let systemd = &*self.helper.systemd;
        let json = serde_json::to_string(step)
            .map_err(|e| Refusal::failed(format!("the step cannot be written: {e}")))?;
        let unit = unit::volume_step(&policy.host, &policy.layout.volumes_dir(), id, json);
        // Left by a helper that ended while it waited.
        if systemd.status(&unit.name)?.is_some() {
            drop(Ending(systemd, &unit.name));
        }
        let null = Helper::null()?;
        let since = SystemTime::now();
        // Before the start: systemd may start the unit and the answer be
        // lost.
        let ending = Ending(systemd, &unit.name);
        systemd.start(
            &unit,
            Handles {
                environment: None,
                log: null.as_fd(),
                null: null.as_fd(),
            },
        )?;
        let deadline = Instant::now() + policy.volume_limits.step;
        let status = loop {
            let record = systemd.status(&unit.name)?;
            match record.as_ref().map(|r| r.info.state) {
                Some(UnitState::Exited) => return Ok(()),
                Some(UnitState::Failed) => break record.and_then(|r| r.info.exit_code),
                None => break None,
                Some(_) if Instant::now() >= deadline => {
                    return Err(Refusal::failed(format!(
                        "the step of volume {id} did not end within {} s and was stopped",
                        policy.volume_limits.step.as_secs().max(1)
                    )));
                }
                Some(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        drop(ending);
        let said = systemd
            .journal(
                &unit.name,
                since.checked_sub(Duration::from_secs(1)).unwrap_or(since),
            )
            .into_iter()
            .rfind(|line| line.starts_with("openseat-helper: "));
        let why = said.unwrap_or_else(|| format!("`journalctl -u {}` says why", unit.name));
        match status.and_then(|status| u8::try_from(status).ok()) {
            Some(STEP_NO_PROJECT) => {
                self.note_failed(why);
                Err(no_quota(PROJECTS_IN_USE))
            }
            Some(STEP_NO_QUOTA) => Err(no_quota(why)),
            Some(STEP_NOT_EMPTY) => Err(not_empty(id)),
            _ => Err(Refusal::failed(format!(
                "the step of volume {id} failed: {why}"
            ))),
        }
    }
}

/// Stops a step's unit when dropped, waits until it is gone, and makes
/// systemd forget it.
struct Ending<'a>(&'a dyn Systemd, &'a str);

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        let Self(systemd, unit) = self;
        let _ = systemd.stop(unit);
        let deadline = Instant::now() + STOP_WAIT;
        // `Exited` alone is not the end: the unit stays so (it is
        // `RemainAfterExit`) until its stop is done.
        while let Ok(Some(record)) = systemd.status(unit)
            && record.info.state != UnitState::Failed
            && !(record.info.state == UnitState::Exited && record.settling)
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = systemd.reset_failed(unit);
    }
}

/// `stop`, or that `limit` from now is over.
fn until(limit: Duration, stop: &dyn Fn() -> bool) -> impl Fn() -> bool + '_ {
    let end = Instant::now() + limit;
    move || stop() || Instant::now() >= end
}

/// Counts what is beneath the open directory `top`; see
/// [`Volumes::measure`]. No link is followed and nothing on another file
/// system is entered. Nothing is changed, so an entry that is gone or is
/// swapped while the walk runs is left out.
/// `max_linked` is [`VolumeLimits::linked`].
fn measure_tree(
    top: OwnedFd,
    gid: u32,
    max_linked: usize,
    stop: &dyn Fn() -> bool,
) -> Done<Measured> {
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
                "the measure stopped before its end: it took too long, or the Hub's call ended",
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
        if kind != FileType::Directory
            && stat.st_nlink > 1
            && linked.len() >= max_linked
            && !linked.contains(&stat.st_ino)
        {
            return Err(Refusal::refused(format!(
                "the volume has more than {max_linked} files with several names and cannot be \
                 measured"
            )));
        }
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
        files::reach(files::Point::BeforeOpen, name)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A directory swapped for a link between the look at it and its
    /// opening: nothing behind the link is counted.
    #[test]
    fn a_directory_swapped_right_before_it_is_opened_is_not_measured() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("file"), b"x").unwrap();
        let top = dir.path().join("t");
        std::fs::create_dir_all(top.join("sub")).unwrap();
        let swapped = std::rc::Rc::new(std::cell::Cell::new(false));
        let (seen, inside) = (swapped.clone(), top.join("sub"));
        files::hook::set(move |_, _| {
            if !seen.replace(true) {
                std::fs::remove_dir(&inside).unwrap();
                symlink(&outside, &inside).unwrap();
            }
            Ok(())
        });
        let measured = measure_tree(files::open_root(&top).unwrap(), 1, 10, &|| false).unwrap();
        assert!(swapped.get(), "the hook ran");
        assert_eq!(measured.files, 0, "the link was followed");
    }

    #[test]
    fn what_the_programs_print_is_read_strictly() {
        assert_eq!(
            parse_project("500001 ---------P---- a b"),
            Some((500_001, "---------P----", "a b"))
        );
        assert_eq!(
            parse_project("    0 -------- ."),
            Some((0, "--------", "."))
        );
        for bad in ["", "x - a", "-1 - a", "1 -", "lsattr: failed"] {
            assert_eq!(parse_project(bad), None, "{bad}");
        }
        let head = "Project,BlockStatus,FileStatus,BlockUsed,BlockSoftLimit,BlockHardLimit,\
                    BlockGrace,FileUsed,FileSoftLimit,FileHardLimit,FileGrace\n";
        let line = "#7,ok,ok,4,0,977,0,1,0,1024,0\n";
        let limits = |text: &str, project| {
            let usage = parse_report(text)?.get(&project).copied();
            Some(usage.unwrap_or_default().limits)
        };
        assert_eq!(limits(&format!("{head}{line}"), 7), Some((977, 1024)));
        assert_eq!(parse_report(line).unwrap()[&7].used, (4, 1));
        assert_eq!(limits(&format!("{head}{line}"), 77), Some((0, 0)));
        assert_eq!(limits(&format!("{line}{line}"), 7), None);
        assert_eq!(limits("#7,ok,ok,4,0,977,0", 7), None);
    }

    #[test]
    fn the_limit_of_inodes_follows_the_size() {
        assert_eq!(hard_limits(0), (0, 0));
        assert_eq!(hard_limits(1), (1, QUOTA_MIN_INODES));
        assert_eq!(hard_limits(16 * 1024 * 1024), (16 * 1024, 1024));
        assert_eq!(hard_limits(1 << 30), (1 << 20, 65_536));
        assert_eq!(hard_limits((1 << 30) + 1), ((1 << 20) + 1, 65_537));
        assert_eq!(hard_limits(1 << 60), (1 << 50, 1 << 46));
    }
}
