//! `openseat-helper watch-disk [KIND] BYTES DIRECTORY... -- COMMAND
//! [ARGUMENT]...`: runs a command of a Rust or Elixir build and stops it
//! when the directories it writes to (the build's scratch directory and the
//! environment) hold more than the limit together (`builds.rust.disk`,
//! `builds.elixir.disk`), or when the disk they are on is nearly full. KIND
//! is one of [`Kind`]'s words; without it the build is a Rust one.
//!
//! It runs inside the build's unit, as the build's user. The command runs
//! in a process group of its own, which is ended when it is stopped. A
//! command that starts a process of its own group, or one that leaves one
//! behind, is not reached by this: on `systemd` the unit's stop ends every
//! process of the unit's control group. But systemd leaves alone what one
//! command of a unit left when it starts the next, so for an Elixir build
//! the watch ends all of that before it ends itself, and measures meanwhile
//! as before: see [`end_what_is_left`]. The measure is a soft limit: the
//! size is taken every 15 seconds, so a build may pass the limit a little
//! before it is stopped. A directory the build's user cannot read counts as
//! over the limit, because what it holds cannot be measured. The free-space
//! check ([`reserve_for`]: 1 GiB or 5 % of the disk, whichever is smaller)
//! also catches files that were deleted and are still open.

use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use openseat_types::helper_protocol::{BUILD_STEP_STATUS_BASE, ELIXIR_COMPILE_STEPS};
pub use openseat_types::helper_protocol::{DISK_LIMIT_STATUS, DISK_LOW_STATUS};

/// How often the scratch directory is measured.
pub const INTERVAL: Duration = Duration::from_secs(15);

/// The status when the command could not be run.
const NOT_RUN: u8 = 126;

/// The most free space the check asks for: one GiB.
pub const MAX_RESERVE: u64 = 1 << 30;

/// The free space below which a build is stopped: 1 GiB or 5 % of the
/// disk, whichever is smaller.
pub fn reserve_for(total: u64) -> u64 {
    MAX_RESERVE.min(total / 20)
}

/// The free bytes and the total of the disk `dir` is on.
#[allow(clippy::useless_conversion)] // the field is not a `u64` on every platform
fn disk_of(dir: &Path) -> Option<(u64, u64)> {
    let stat = rustix::fs::statvfs(dir).ok()?;
    let unit = u64::from(stat.f_frsize);
    Some((
        stat.f_bavail.saturating_mul(unit),
        stat.f_blocks.saturating_mul(unit),
    ))
}

/// Whether any disk the directories are on has less than `reserve` bytes
/// free. A disk is looked at once, whatever number of directories is on it.
fn low_on_space(dirs: &[PathBuf], reserve: u64) -> bool {
    let mut seen = Vec::new();
    for dir in dirs {
        let Ok(meta) = std::fs::metadata(dir) else {
            continue;
        };
        if seen.contains(&meta.dev()) {
            continue;
        }
        seen.push(meta.dev());
        if disk_of(dir).is_some_and(|(free, _)| free < reserve) {
            return true;
        }
    }
    false
}

/// The reserve for the disk `dir` is on.
pub fn default_reserve(dir: &Path) -> u64 {
    disk_of(dir).map_or(MAX_RESERVE, |(_, total)| reserve_for(total))
}

/// The size of every file beneath `dir`, in bytes on the disk
/// (`st_blocks * 512`). Links are not followed, and nothing on another
/// file system is counted. The tree is walked by directory handle, so the
/// length of a path never matters and a directory swapped for a link
/// meanwhile is not followed. Every error but a name that is gone means the
/// size cannot be known, and counts as `u64::MAX`, over any limit. A
/// directory of the build's user without the modes to read it is given
/// them (`u+rwx`) through its handle, as a dependency's own build may need
/// its files again.
pub fn measure_tree(dir: &Path) -> u64 {
    measure_with(dir, &mut || {})
}

/// [`measure_tree`], with `between` called after each directory entry is
/// looked at and before it is opened, where a test changes it.
///
/// An entry that was a directory and is a link or a file when it is looked
/// at again makes the measure unsettled: something swaps it while the walk
/// runs. The whole tree is then walked once more at once. A swap that
/// happened once passes; the measure that is unsettled twice is over the
/// limit, as a swap in a loop is the only way to hide a tree from a walk.
fn measure_with(dir: &Path, between: &mut dyn FnMut()) -> u64 {
    use rustix::fs::CWD;
    let me = rustix::process::geteuid().as_raw();
    for _ in 0..2 {
        let root = match open_directory(CWD, dir.as_os_str(), me) {
            Ok(Some(fd)) => fd,
            Ok(None) => return 0,
            Err(_) => return u64::MAX,
        };
        let Ok(stat) = rustix::fs::fstat(&root) else {
            return u64::MAX;
        };
        let mut total = 0u64;
        let mut unsettled = false;
        match walk(root, stat.st_dev, me, &mut total, &mut unsettled, between) {
            Ok(()) if !unsettled => return total,
            Ok(()) => {}
            Err(()) => return u64::MAX,
        }
    }
    u64::MAX
}

/// Why a directory could not be opened.
#[derive(Debug, PartialEq, Eq)]
enum Open {
    /// It is a link or a file now: it was a directory when its name was
    /// read, and something changed it since. Looked at once more.
    Swapped,
    /// Anything else, even after its own owner's modes were widened.
    Failed,
}

/// Opens a directory by name without following a link. `Ok(None)`: it is
/// gone.
fn open_directory(
    parent: impl rustix::fd::AsFd,
    name: &std::ffi::OsStr,
    me: u32,
) -> Result<Option<rustix::fd::OwnedFd>, Open> {
    use rustix::fs::{Mode, OFlags, openat};
    use rustix::io::Errno;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match openat(&parent, name, flags, Mode::empty()) {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::NOENT) => Ok(None),
        Err(Errno::LOOP | Errno::NOTDIR) => Err(Open::Swapped),
        Err(Errno::ACCESS) => {
            // Its owner may widen it: look at it without reading it.
            let path_flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let held =
                openat(&parent, name, path_flags, Mode::empty()).map_err(|_| Open::Failed)?;
            let stat = rustix::fs::fstat(&held).map_err(|_| Open::Failed)?;
            if stat.st_uid != me {
                return Err(Open::Failed);
            }
            let through = format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&held));
            let mode = Mode::from_raw_mode(stat.st_mode & 0o7777) | Mode::RWXU;
            rustix::fs::chmodat(
                rustix::fs::CWD,
                through.as_str(),
                mode,
                rustix::fs::AtFlags::empty(),
            )
            .map_err(|_| Open::Failed)?;
            openat(&parent, name, flags, Mode::empty())
                .map(Some)
                .map_err(|_| Open::Failed)
        }
        Err(_) => Err(Open::Failed),
    }
}

/// Adds the size of everything beneath the open directory `fd`.
fn walk(
    fd: rustix::fd::OwnedFd,
    device: u64,
    me: u32,
    total: &mut u64,
    unsettled: &mut bool,
    between: &mut dyn FnMut(),
) -> Result<(), ()> {
    use rustix::fs::{AtFlags, Dir, FileType, Mode, fchmod, fstat, statat};
    use rustix::io::Errno;
    let stat = fstat(&fd).map_err(|_| ())?;
    if stat.st_uid == me && stat.st_mode & 0o700 != 0o700 {
        let widened = Mode::from_raw_mode(stat.st_mode & 0o7777) | Mode::RWXU;
        fchmod(&fd, widened).map_err(|_| ())?;
    }
    // The names first, so that one descriptor per level stays open.
    let mut names = Vec::new();
    {
        let mut dir = Dir::read_from(&fd).map_err(|_| ())?;
        while let Some(entry) = dir.read() {
            let entry = entry.map_err(|_| ())?;
            let name = entry.file_name().to_bytes();
            if name != b"." && name != b".." {
                names.push(std::ffi::OsString::from(
                    <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(name),
                ));
            }
        }
    }
    for name in names {
        // An entry that turns into a link or a file between its name being
        // read and its being opened is looked at once more, so that a build
        // that swaps directories does not stop by chance.
        for attempt in 0..2 {
            let stat = match statat(&fd, name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(Errno::NOENT) => break,
                Err(_) => return Err(()),
            };
            if stat.st_dev != device {
                break;
            }
            let size = u64::try_from(stat.st_blocks)
                .unwrap_or(0)
                .saturating_mul(512);
            if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
                if attempt == 1 {
                    // A directory a moment ago.
                    *unsettled = true;
                } else {
                    *total = total.saturating_add(size);
                }
                break;
            }
            between();
            match open_directory(&fd, name.as_os_str(), me) {
                Ok(Some(child)) => {
                    *total = total.saturating_add(size);
                    walk(child, device, me, total, unsettled, between)?;
                    break;
                }
                Ok(None) => break,
                Err(Open::Swapped) if attempt == 0 => {}
                Err(Open::Swapped) => {
                    *unsettled = true;
                    break;
                }
                Err(_) => return Err(()),
            }
        }
    }
    Ok(())
}

/// The limit as the message says it, in GiB.
fn gib(bytes: u64) -> String {
    const GIB: u64 = 1 << 30;
    if bytes.is_multiple_of(GIB) {
        (bytes / GIB).to_string()
    } else {
        format!("{:.1}", bytes as f64 / GIB as f64)
    }
}

/// The crates a build fetched and their bytes, counted once its command has
/// ended (the build user cannot change them meanwhile, and a link is never
/// followed): the `.crate` files below
/// `cargo-home/registry/cache/*/` of each directory. A directory without
/// such a cache counts nothing.
pub fn fetched_crates(dirs: &[PathBuf]) -> (u64, u64) {
    let (mut crates, mut bytes) = (0u64, 0u64);
    for dir in dirs {
        let Ok(registries) = std::fs::read_dir(dir.join("cargo-home/registry/cache")) else {
            continue;
        };
        for registry in registries.flatten() {
            let Ok(files) = std::fs::read_dir(registry.path()) else {
                continue;
            };
            for file in files.flatten() {
                // A link is not a file of the cache, and is not followed.
                if let Ok(meta) = std::fs::symlink_metadata(file.path())
                    && meta.is_file()
                    && file.path().extension().is_some_and(|e| e == "crate")
                {
                    crates += 1;
                    bytes = bytes.saturating_add(meta.len());
                }
            }
        }
    }
    (crates, bytes)
}

/// What the command belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Rust,
    /// `openseat-mix fetch`.
    ElixirFetch,
    /// The command with this number of an Elixir build's compile phase.
    Elixir(u8),
}

impl Kind {
    /// Its word on the command line; a Rust build has none.
    pub fn word(self) -> Option<String> {
        match self {
            Kind::Rust => None,
            Kind::ElixirFetch => Some("elixir-fetch".to_owned()),
            Kind::Elixir(step) => Some(format!("elixir-{step}")),
        }
    }

    pub fn parse(word: &str) -> Option<Kind> {
        (1..=ELIXIR_COMPILE_STEPS)
            .filter_map(|step| u8::try_from(step).ok().map(Kind::Elixir))
            .chain([Kind::ElixirFetch])
            .find(|kind| kind.word().as_deref() == Some(word))
    }

    fn disk_key(self) -> &'static str {
        match self {
            Kind::Rust => "builds.rust.disk",
            Kind::ElixirFetch | Kind::Elixir(_) => "builds.elixir.disk",
        }
    }
}

/// Ends every process the command started and left, and returns when none
/// is there any more. This process is their reaper (`PR_SET_CHILD_SUBREAPER`),
/// so whatever loses its parent becomes its child, a process of another
/// group or session too, and none can leave: a unit can make no namespace.
/// A program that goes on starting others faster than they are ended keeps
/// this waiting; `stop` is asked in every round, and the status it gives
/// ends the wait. The watch gives one when the build is over a limit
/// ([`Meter::look_when_due`]); without one, the build's time ends it. The
/// next command does not start in either case.
///
/// `reap` takes the end of one child if there is one, and `children` lists
/// them: [`reap_any`] and [`children`], but in a test.
fn end_what_is_left(
    mut reap: impl FnMut() -> rustix::io::Result<bool>,
    mut children: impl FnMut() -> std::io::Result<Vec<i32>>,
    mut stop: impl FnMut() -> Option<u8>,
) -> Result<Option<u8>, String> {
    use rustix::io::Errno;
    use rustix::process::{Pid, Signal, kill_process};
    loop {
        if let Some(status) = stop() {
            return Ok(Some(status));
        }
        match reap() {
            Err(Errno::CHILD) => return Ok(None),
            Ok(true) | Err(Errno::INTR) => continue,
            Ok(false) => {}
            Err(e) => return Err(format!("cannot wait for them: {e}")),
        }
        // Children not yet waited for: their numbers are nobody else's.
        for pid in children().map_err(|e| format!("cannot list them: {e}"))? {
            if let Some(pid) = Pid::from_raw(pid) {
                let _ = kill_process(pid, Signal::KILL);
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Ends what it can of the processes of an Elixir build that is stopped at a
/// limit, for a second at most. The unit's stop ends whatever is there
/// still, but asks with SIGTERM first and waits for the unit's stop time:
/// what does not listen would write on meanwhile.
fn end_at_the_limit() {
    let until = Instant::now() + Duration::from_secs(1);
    let _ = end_what_is_left(reap_any, children, || {
        (Instant::now() >= until).then_some(0)
    });
}

fn reap_any() -> rustix::io::Result<bool> {
    rustix::process::wait(rustix::process::WaitOptions::NOHANG).map(|ended| ended.is_some())
}

/// Takes the end of every child but the command itself, whose status is
/// [`Child::try_wait`]'s to take. Those are processes that lost their
/// parent: as zombies they would count against the unit's process limit
/// until the command ends. What fails here is left to
/// [`end_what_is_left`].
///
/// [`Child::try_wait`]: std::process::Child::try_wait
fn reap_adopted(command: u32) {
    use rustix::process::{Pid, WaitOptions, waitpid};
    let others = children().unwrap_or_default();
    for pid in others
        .into_iter()
        .filter(|pid| pid.unsigned_abs() != command)
    {
        let _ = waitpid(Pid::from_raw(pid), WaitOptions::NOHANG);
    }
}

/// The status the watch ends with: the command's, or a failure where what it
/// left behind could not be ended, since the next command would then run
/// beside it. A numbered command of an Elixir build is named by it.
fn final_status(kind: Kind, command: u8, left: Result<(), String>) -> u8 {
    let status = match left {
        Ok(()) => command,
        Err(why) => {
            eprintln!("openseat-helper: the command left processes behind, and {why}");
            1
        }
    };
    match kind {
        Kind::Elixir(step) if status != 0 => BUILD_STEP_STATUS_BASE + step,
        Kind::Rust | Kind::ElixirFetch | Kind::Elixir(_) => status,
    }
}

/// The children of this process, as the kernel lists them for each thread.
/// Unlike a look through `/proc` it shows those that hide.
fn children() -> std::io::Result<Vec<i32>> {
    let mut found = Vec::new();
    for thread in std::fs::read_dir("/proc/self/task")? {
        let list = std::fs::read_to_string(thread?.path().join("children"))?;
        found.extend(
            list.split_whitespace()
                .filter_map(|pid| pid.parse::<i32>().ok()),
        );
    }
    Ok(found)
}

/// The measure of a build: its size every `interval`, and the free space.
struct Meter<'a> {
    kind: Kind,
    dirs: &'a [PathBuf],
    limit: u64,
    reserve: u64,
    interval: Duration,
    next: Instant,
    peak: u64,
}

impl Meter<'_> {
    fn measure(&mut self) -> u64 {
        let size = self
            .dirs
            .iter()
            .fold(0u64, |sum, dir| sum.saturating_add(measure_tree(dir)));
        self.peak = self.peak.max(size);
        size
    }

    /// Measures. The status to end with, once it has said why, when the build
    /// is to be stopped: [`DISK_LOW_STATUS`] or [`DISK_LIMIT_STATUS`].
    fn look(&mut self) -> Option<u8> {
        let size = self.measure();
        if low_on_space(self.dirs, self.reserve) {
            eprintln!(
                "openseat: the disk has less than {} MiB free; the build is stopped",
                self.reserve >> 20
            );
            return Some(DISK_LOW_STATUS);
        }
        if size <= self.limit {
            return None;
        }
        if size == u64::MAX {
            eprintln!(
                "openseat: a directory of the build cannot be read, so its size is \
                 not known; the build is stopped"
            );
        } else {
            eprintln!(
                "openseat: the build wrote more than {} GiB ({}); it is stopped",
                gib(self.limit),
                self.kind.disk_key()
            );
        }
        Some(DISK_LIMIT_STATUS)
    }

    /// [`Self::look`], but only when an interval has passed since the last.
    fn look_when_due(&mut self) -> Option<u8> {
        if Instant::now() < self.next {
            return None;
        }
        self.next = Instant::now() + self.interval;
        self.look()
    }

    fn say_peak(&self) {
        eprintln!("openseat: peak scratch {}", self.peak);
    }
}

/// Runs `argv`, measuring `dirs` together every `interval`. Returns the
/// status to end with: the command's own (a signal is `128 + n`), `126`
/// when it could not be run, [`DISK_LIMIT_STATUS`] when it was stopped for
/// writing more than `limit` bytes, and [`DISK_LOW_STATUS`] when it was
/// stopped because a disk of the directories had less than `reserve` bytes
/// free. The failure of a numbered command of an Elixir build is
/// [`BUILD_STEP_STATUS_BASE`] and its number.
///
/// For an Elixir build the two statuses of the disk also cover what the
/// command left behind: it is measured while it is ended, and once more
/// after that. The unit fails with them, and systemd then ends every process
/// that is still in its control group (`KillMode=control-group`).
pub fn watch_disk(
    kind: Kind,
    dirs: &[PathBuf],
    limit: u64,
    reserve: u64,
    interval: Duration,
    argv: &[OsString],
) -> u8 {
    let Some((program, arguments)) = argv.split_first() else {
        eprintln!("openseat-helper: `watch-disk` needs a command");
        return 2;
    };
    let ends_the_rest = kind != Kind::Rust;
    if ends_the_rest
        && let Err(e) = rustix::process::set_child_subreaper(Some(rustix::process::getpid()))
    {
        eprintln!("openseat-helper: cannot become the reaper of the command: {e}");
        return NOT_RUN;
    }
    let mut child = match Command::new(program)
        .args(arguments)
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            eprintln!(
                "openseat-helper: cannot run `{}`: {e}",
                Path::new(program).display()
            );
            return NOT_RUN;
        }
    };
    let group = i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw);
    let mut meter = Meter {
        kind,
        dirs,
        limit,
        reserve,
        interval,
        next: Instant::now() + interval,
        peak: 0,
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                break status
                    .code()
                    .map(|c| u8::try_from(c & 0xff).unwrap_or(1))
                    // Only the watch itself ends with these numbers.
                    .map(|c| {
                        if matches!(c, DISK_LOW_STATUS | DISK_LIMIT_STATUS | NOT_RUN) {
                            1
                        } else {
                            c
                        }
                    })
                    .or_else(|| {
                        status
                            .signal()
                            .map(|n| u8::try_from(128 + n).unwrap_or(255))
                    })
                    .unwrap_or(1);
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("openseat-helper: cannot wait for the command: {e}");
                break 1;
            }
        }
        if ends_the_rest {
            reap_adopted(child.id());
        }
        if let Some(stopped) = meter.look_when_due() {
            if let Some(pid) = group {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            if ends_the_rest {
                end_at_the_limit();
            }
            meter.say_peak();
            return stopped;
        }
        std::thread::sleep(Duration::from_millis(10).min(interval));
    };
    let mut left = Ok(());
    if ends_the_rest {
        let ended = end_what_is_left(reap_any, children, || meter.look_when_due());
        let stopped = match ended {
            Ok(Some(stopped)) => Some(stopped),
            Ok(None) => meter.look(),
            Err(why) => {
                left = Err(why);
                meter.look()
            }
        };
        if let Some(stopped) = stopped {
            end_at_the_limit();
            meter.say_peak();
            return stopped;
        }
    } else {
        meter.measure();
    }
    if kind == Kind::Rust {
        // For the Hub's log, which cannot read the build user's directories.
        let (crates, bytes) = fetched_crates(dirs);
        // Always: a Hub that finds no such line knows the helper is older.
        eprintln!("openseat: fetched {crates} crates, {bytes} bytes");
    }
    meter.say_peak();
    final_status(kind, status, left)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str, dirs: &[&Path]) -> Vec<OsString> {
        let mut argv: Vec<OsString> = vec!["/bin/sh".into(), "-c".into(), script.into()];
        argv.extend(dirs.iter().map(|d| d.as_os_str().to_owned()));
        argv
    }

    fn paths(dirs: &[&Path]) -> Vec<PathBuf> {
        dirs.iter().map(|d| d.to_path_buf()).collect()
    }

    const STEP: Duration = Duration::from_millis(50);

    /// No child is made here: `wait` for any would take those of the other
    /// tests of this program.
    #[test]
    fn a_command_whose_children_cannot_be_listed_has_failed() {
        let denied = || Err(std::io::ErrorKind::PermissionDenied.into());
        let left = end_what_is_left(|| Ok(false), denied, || None).map(|_| ());
        let why = left.clone().unwrap_err();
        assert!(why.starts_with("cannot list them: "), "{why}");
        // A command that ended well has failed then, and is named.
        assert_eq!(final_status(Kind::Elixir(4), 0, left.clone()), 94);
        assert_eq!(final_status(Kind::ElixirFetch, 0, left), 1);

        let left = end_what_is_left(|| Err(rustix::io::Errno::INVAL), denied, || None);
        assert!(left.unwrap_err().starts_with("cannot wait for them: "));

        // With no child left nothing is listed.
        let mut ends = [Ok(true), Err(rustix::io::Errno::INTR)].into_iter();
        let reap = || ends.next().unwrap_or(Err(rustix::io::Errno::CHILD));
        let left = end_what_is_left(reap, denied, || None);
        assert_eq!(left, Ok(None));
        assert_eq!(final_status(Kind::Elixir(4), 0, left.map(|_| ())), 0);
    }

    /// As above, no child is made here. Something ends in every round, and
    /// there is always more.
    #[test]
    fn the_wait_for_what_is_left_ends_when_the_build_is_over_a_limit() {
        let mut rounds = 0;
        let stop = || {
            rounds += 1;
            (rounds == 100).then_some(DISK_LIMIT_STATUS)
        };
        let left = end_what_is_left(|| Ok(true), || Ok(Vec::new()), stop);
        assert_eq!(left, Ok(Some(DISK_LIMIT_STATUS)));

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("big"), vec![1u8; 100_000]).unwrap();
        let dirs = paths(&[dir.path()]);
        let look = |limit, reserve, wait| {
            let mut meter = Meter {
                kind: Kind::Elixir(1),
                dirs: &dirs,
                limit,
                reserve,
                interval: STEP,
                next: Instant::now() + wait,
                peak: 0,
            };
            let since = Instant::now();
            let stop = || {
                let given = meter.look_when_due();
                // A build within its limits goes on.
                given.or_else(|| (since.elapsed() > STEP * 10).then_some(0))
            };
            let left = end_what_is_left(|| Ok(true), || Ok(Vec::new()), stop);
            (left.unwrap(), meter.peak >= 100_000)
        };
        assert_eq!(look(50_000, 0, STEP), (Some(DISK_LIMIT_STATUS), true));
        // The free space goes first, as while a command runs.
        for limit in [50_000, u64::MAX] {
            assert_eq!(look(limit, u64::MAX, STEP), (Some(DISK_LOW_STATUS), true));
        }
        assert_eq!(look(1 << 30, 0, STEP), (Some(0), true));
        // Not before it is due.
        assert_eq!(look(50_000, u64::MAX, STEP * 1000), (Some(0), false));
    }

    #[test]
    fn a_command_that_writes_past_the_limit_is_stopped_with_the_disk_status() {
        let dir = tempfile::tempdir().unwrap();
        let script = "head -c 4000000 /dev/zero > \"$0/big\"; sleep 5";
        let started = Instant::now();
        let status = watch_disk(
            Kind::Rust,
            &paths(&[dir.path()]),
            1 << 20,
            0,
            STEP,
            &sh(script, &[dir.path()]),
        );
        assert_eq!(status, DISK_LIMIT_STATUS);
        assert!(started.elapsed() < Duration::from_secs(2));
        // Within the limit, the command's own status.
        let dir = tempfile::tempdir().unwrap();
        let run = |script: &str| {
            watch_disk(
                Kind::Rust,
                &paths(&[dir.path()]),
                16 << 20,
                0,
                STEP,
                &sh(script, &[dir.path()]),
            )
        };
        assert_eq!(run("head -c 4000000 /dev/zero > \"$0/big\"; sleep 0.2"), 0);
        assert_eq!(run("exit 7"), 7);
        assert_eq!(run("kill -TERM $$"), 128 + 15);
        let missing = ["/nonexistent/program".into()];
        assert_eq!(
            watch_disk(Kind::Rust, &paths(&[dir.path()]), 1, 0, STEP, &missing),
            NOT_RUN
        );
    }

    #[test]
    fn a_file_written_under_the_environment_is_counted_with_the_scratch() {
        let scratch = tempfile::tempdir().unwrap();
        let env = tempfile::tempdir().unwrap();
        // 3 MB in each: under 4 MB alone, over it together.
        let script = "head -c 3000000 /dev/zero > \"$0/a\"; head -c 3000000 /dev/zero > \"$1/b\"; \
                      sleep 5";
        let status = watch_disk(
            Kind::Rust,
            &paths(&[scratch.path(), env.path()]),
            4_000_000,
            0,
            STEP,
            &sh(script, &[scratch.path(), env.path()]),
        );
        assert_eq!(status, DISK_LIMIT_STATUS);
        // Only the environment is written, and it is over the limit alone.
        let status = watch_disk(
            Kind::Rust,
            &paths(&[scratch.path(), env.path()]),
            2_000_000,
            0,
            STEP,
            &sh(
                "head -c 4000000 /dev/zero > \"$1/c\"; sleep 5",
                &[scratch.path(), env.path()],
            ),
        );
        assert_eq!(status, DISK_LIMIT_STATUS);
    }

    #[test]
    fn a_directory_with_odd_modes_of_the_build_user_is_widened_and_measured() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let odd = dir.path().join("odd");
        std::fs::create_dir(&odd).unwrap();
        std::fs::write(odd.join("a"), vec![1u8; 100_000]).unwrap();
        std::fs::set_permissions(&odd, std::fs::Permissions::from_mode(0o0)).unwrap();
        let size = measure_tree(dir.path());
        assert!((100_000..300_000).contains(&size), "{size}");
        assert_eq!(
            std::fs::metadata(&odd).unwrap().permissions().mode() & 0o700,
            0o700
        );
    }

    #[test]
    fn a_name_that_is_a_link_or_a_file_is_told_from_one_that_cannot_be_opened() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file"), b"x").unwrap();
        std::os::unix::fs::symlink(dir.path(), dir.path().join("link")).unwrap();
        let parent = rustix::fs::open(
            dir.path(),
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
        let me = rustix::process::geteuid().as_raw();
        for name in ["file", "link"] {
            let got = open_directory(&parent, std::ffi::OsStr::new(name), me);
            assert_eq!(got.err(), Some(Open::Swapped), "{name}");
        }
        assert!(matches!(
            open_directory(&parent, std::ffi::OsStr::new("gone"), me),
            Ok(None)
        ));
        // A link or a file in the tree is counted as itself, and is no failure.
        assert!(measure_tree(dir.path()) < u64::MAX);
    }

    /// A tree with the directory `d` (holding 1 MB) and the file `f`.
    fn swappable() -> (tempfile::TempDir, impl Fn()) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/big"), vec![1u8; 1_000_000]).unwrap();
        std::fs::write(dir.path().join("f"), b"").unwrap();
        let (a, b) = (dir.path().join("d"), dir.path().join("f"));
        let swap = move || {
            rustix::fs::renameat_with(
                rustix::fs::CWD,
                &a,
                rustix::fs::CWD,
                &b,
                rustix::fs::RenameFlags::EXCHANGE,
            )
            .unwrap();
        };
        (dir, swap)
    }

    #[test]
    fn a_swap_that_happens_once_passes_and_one_in_a_loop_stops_the_build() {
        // Once: the walk is unsettled, walks again, and counts the tree.
        let (dir, swap) = swappable();
        let mut calls = 0;
        let size = measure_with(dir.path(), &mut || {
            calls += 1;
            if calls == 1 {
                swap();
            }
        });
        assert!((1_000_000..u64::MAX).contains(&size), "{size}");
        // At every look at an entry: over any limit.
        let (dir, swap) = swappable();
        assert_eq!(measure_with(dir.path(), &mut || swap()), u64::MAX);
        // No swap: the plain figure.
        let (dir, _) = swappable();
        let size = measure_tree(dir.path());
        assert!((1_000_000..u64::MAX).contains(&size), "{size}");
    }

    #[test]
    fn a_tree_swapped_by_another_thread_in_a_loop_is_measured_without_hanging() {
        let (dir, swap) = swappable();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&stop);
        let swapper = std::thread::spawn(move || {
            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                swap();
            }
        });
        let started = std::time::Instant::now();
        for _ in 0..200 {
            measure_tree(dir.path());
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        swapper.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn a_tree_deeper_than_the_longest_path_is_measured_and_stopped() {
        use rustix::fs::{CWD, Mode, OFlags, mkdirat, openat};
        let dir = tempfile::tempdir().unwrap();
        let mut fd = openat(
            CWD,
            dir.path(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        let name = "d".repeat(200);
        for _ in 0..25 {
            mkdirat(&fd, name.as_str(), Mode::from_raw_mode(0o755)).unwrap();
            fd = openat(
                &fd,
                name.as_str(),
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .unwrap();
        }
        let file = openat(
            &fd,
            "big",
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o644),
        )
        .unwrap();
        std::io::Write::write_all(&mut std::fs::File::from(file), &vec![1u8; 4_000_000]).unwrap();
        let size = measure_tree(dir.path());
        assert!((4_000_000..5_000_000).contains(&size), "{size}");
        let started = Instant::now();
        let status = watch_disk(
            Kind::Rust,
            &paths(&[dir.path()]),
            1 << 20,
            0,
            STEP,
            &sh("sleep 5", &[dir.path()]),
        );
        assert_eq!(status, DISK_LIMIT_STATUS);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_disk_nearly_full_stops_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        // A reserve no disk has free.
        let status = watch_disk(
            Kind::Rust,
            &paths(&[dir.path()]),
            u64::MAX - 1,
            u64::MAX,
            STEP,
            &sh("sleep 5", &[dir.path()]),
        );
        assert_eq!(status, DISK_LOW_STATUS);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(reserve_for(100 << 30), 1 << 30);
        assert_eq!(reserve_for(10 << 30), (10 << 30) / 20);
        assert!(default_reserve(dir.path()) > 0);
    }

    #[test]
    fn a_command_cannot_end_with_a_number_only_the_watch_gives() {
        let dir = tempfile::tempdir().unwrap();
        for own in [88, 89, 126] {
            let status = watch_disk(
                Kind::Rust,
                &paths(&[dir.path()]),
                u64::MAX,
                0,
                STEP,
                &sh(&format!("exit {own}"), &[dir.path()]),
            );
            assert_eq!(status, 1, "a command that ends with {own}");
        }
    }

    #[test]
    fn the_measure_counts_blocks_and_not_links() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), vec![1u8; 100_000]).unwrap();
        std::fs::create_dir(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/b"), vec![1u8; 100_000]).unwrap();
        std::os::unix::fs::symlink("/usr", dir.path().join("link")).unwrap();
        let size = measure_tree(dir.path());
        assert!((200_000..400_000).contains(&size), "{size}");
    }

    #[test]
    fn the_crates_a_build_fetched_are_counted_for_the_hubs_log() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cargo-home/registry/cache/index-1");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("a-0.1.0.crate"), vec![0u8; 100]).unwrap();
        std::fs::write(cache.join("b-0.2.0.crate"), vec![0u8; 50]).unwrap();
        std::fs::write(cache.join("note.txt"), "x").unwrap();
        let none = tempfile::tempdir().unwrap();
        assert_eq!(
            fetched_crates(&[dir.path().to_owned(), none.path().to_owned()]),
            (2, 150)
        );
        assert_eq!(fetched_crates(&[none.path().to_owned()]), (0, 0));
    }
}
