//! Creating, handing over and removing trees without following links.
//!
//! Every tree handled here was written by code the helper does not trust:
//! a publisher's application, a package's build script, or a Hub that may
//! have been taken over. So nothing here resolves a path string twice. A
//! directory is opened once, relative to an already open directory and
//! with `O_NOFOLLOW`; everything beneath it is reached through that
//! descriptor. What is checked and what is changed is always the same open
//! file, never a name looked up again.
//!
//! Two rules differ on purpose:
//!
//! *   Handing a tree over (changing owner and mode) REFUSES a file with a
//!     set-user-id or set-group-id bit, a file with more than one hard
//!     link, and anything that is not a directory, a regular file or a
//!     link. Changing the owner of a hard link would change a file outside
//!     the tree.
//! *   Removing a tree removes NAMES only (`unlinkat`), so it copes with
//!     all of those: a planted link is removed, not followed; a hard link
//!     to an outside file loses one name and the outside file is untouched.
//!     What was found is counted, so that it can be logged.
//!
//! This part does not need systemd and is tested as root in temporary
//! directories.

use rustix::fs::{AtFlags, Dir, FileType, Gid, Mode, OFlags, Stat, Uid, XattrFlags};
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

/// A user and a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
}

/// Why a file operation was not done.
#[derive(Debug)]
pub enum FileError {
    /// What should be there is not.
    NotFound(String),
    /// What is on the disk forbids it. Nothing outside the tree was
    /// touched.
    Refused(String),
    /// The system said no.
    Failed(String),
}

impl std::fmt::Display for FileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FileError::NotFound(m) | FileError::Refused(m) | FileError::Failed(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for FileError {}

pub type Result<T> = std::result::Result<T, FileError>;

fn failed(what: &str, name: &OsStr, e: Errno) -> FileError {
    let text = format!("cannot {what} `{}`: {e}", name.to_string_lossy());
    if e == Errno::NOENT {
        FileError::NotFound(text)
    } else {
        FileError::Failed(text)
    }
}

fn refused(name: &OsStr, why: &str) -> FileError {
    FileError::Refused(format!("`{}` {why}", name.to_string_lossy()))
}

/// How deep a tree may be for a hand-over. A deeper tree is refused.
pub const MAX_HAND_OVER_DEPTH: usize = 128;

/// How many entries a tree may have for a hand-over, so that the names of a
/// directory that a build filled are never all held.
pub const MAX_HAND_OVER_ENTRIES: u64 = 2_000_000;

/// How deep a tree may be for [`hand_back`]: one less, because the next
/// [`hand_over`] finds it inside a build's directory.
const MAX_HAND_BACK_DEPTH: usize = MAX_HAND_OVER_DEPTH - 1;

/// How many open directories a removal holds at most. A deeper directory
/// is first moved up to the top of the tree being removed.
const MAX_REMOVE_DEPTH: usize = 32;

/// How many names of a directory a removal holds at once. It holds as many
/// for each directory above it, of which there are [`MAX_REMOVE_DEPTH`] at
/// most.
const BATCH: usize = 4096;

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

fn file_type(stat: &Stat) -> FileType {
    FileType::from_raw_mode(stat.st_mode)
}

fn is_single_name(name: &OsStr) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty() && bytes != b"." && bytes != b".." && !bytes.contains(&b'/')
}

/// Opens a directory the helper trusts: a path from its own configuration,
/// whose parents only root can change.
pub fn open_root(path: &Path) -> Result<OwnedFd> {
    rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| failed("open the directory", path.as_os_str(), e))
}

/// The place an open directory really has, with no link in it, as the
/// kernel gives it for the handle. A directory that was removed or moved
/// out of the file system's view is refused.
pub fn real_path(fd: impl AsFd) -> Result<PathBuf> {
    let name = format!(
        "/proc/self/fd/{}",
        std::os::fd::AsRawFd::as_raw_fd(&fd.as_fd())
    );
    let path = std::fs::read_link(&name).map_err(|e| {
        FileError::Failed(format!(
            "cannot read the place of a directory: {e}; the helper needs `/proc` mounted"
        ))
    })?;
    if path.is_absolute() {
        Ok(path)
    } else {
        Err(FileError::Failed(
            "a directory has no place in the file system".to_owned(),
        ))
    }
}

/// Opens the directory `name` inside `parent`. A link is refused.
pub fn open_dir(parent: impl AsFd, name: &OsStr) -> Result<OwnedFd> {
    if !is_single_name(name) {
        return Err(refused(name, "is not a single name"));
    }
    rustix::fs::openat(parent, name, DIR_FLAGS, Mode::empty()).map_err(|e| match e {
        Errno::LOOP | Errno::NOTDIR => refused(name, "is a link or not a directory"),
        e => failed("open the directory", name, e),
    })
}

/// As [`open_dir`], but `None` when something is mounted there: nothing is
/// asked of its file system, which may never answer.
///
/// Not with `openat2`: the helper's unit has `RestrictSUIDSGID=yes`, and with
/// that systemd answers the call with ENOSYS.
pub fn open_dir_here(parent: impl AsFd, name: &OsStr) -> Result<Option<OwnedFd>> {
    if !is_single_name(name) {
        return Err(refused(name, "is not a single name"));
    }
    let open = |dir: BorrowedFd<'_>, name: &OsStr, flags| {
        rustix::fs::openat(dir, name, flags, Mode::empty()).map_err(|e| match e {
            Errno::LOOP | Errno::NOTDIR => refused(name, "is a link or not a directory"),
            e => failed("open the directory", name, e),
        })
    };
    let parent = parent.as_fd();
    // Only a place: the file system it is on is not asked to open it.
    let place = open(parent, name, DIR_FLAGS | OFlags::PATH)?;
    if mount_of(place.as_fd())? != mount_of(parent)? {
        return Ok(None);
    }
    // The same directory, whatever has the name by now; `.` enters no mount
    // that was put on it since.
    open(place.as_fd(), OsStr::new("."), DIR_FLAGS).map(Some)
}

/// The id of the mount an open file was reached through. The kernel answers
/// this itself, and gives the id to no other mount while the file is open.
fn mount_of(fd: BorrowedFd<'_>) -> Result<u64> {
    let unknown = |why: &dyn std::fmt::Display| {
        FileError::Failed(format!(
            "cannot read the mount of a directory: {why}; the helper needs `/proc` mounted"
        ))
    };
    std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))
        .map_err(|e| unknown(&e))?
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse().ok())
        .ok_or_else(|| unknown(&"there is no `mnt_id`"))
}

/// Opens the directory at `relative` beneath `root`, one part at a time,
/// following no link on the way.
pub fn open_beneath(root: impl AsFd, relative: &Path) -> Result<OwnedFd> {
    let mut current = root
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| FileError::Failed(format!("cannot copy a descriptor: {e}")))?;
    for part in relative.components() {
        match part {
            Component::Normal(name) => current = open_dir(&current, name)?,
            _ => {
                return Err(refused(
                    relative.as_os_str(),
                    "is not a plain path beneath its directory",
                ));
            }
        }
    }
    Ok(current)
}

/// What `name` inside `parent` is, without following a link. `None` when
/// there is no such name.
pub fn stat_at(parent: impl AsFd, name: &OsStr) -> Result<Option<Stat>> {
    match rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(failed("look at", name, e)),
    }
}

/// What an open file is.
pub fn stat_fd(fd: impl AsFd) -> Result<Stat> {
    rustix::fs::fstat(fd).map_err(|e| FileError::Failed(format!("cannot look at a file: {e}")))
}

fn set_owner(fd: impl AsFd, name: &OsStr, owner: Owner) -> Result<()> {
    rustix::fs::fchown(
        fd,
        Some(Uid::from_raw(owner.uid)),
        Some(Gid::from_raw(owner.gid)),
    )
    .map_err(|e| failed("change the owner of", name, e))
}

fn set_mode(fd: impl AsFd, name: &OsStr, mode: u32) -> Result<()> {
    rustix::fs::fchmod(fd, Mode::from_bits_truncate(mode))
        .map_err(|e| failed("change the mode of", name, e))
}

/// Gives the open directory of a volume to root and the volume's group,
/// mode 2770, so that what is made in it gets the group too (GX-25). Only
/// the step of a volume can: the helper's own unit may not set the bit.
pub fn give_volume(dir: impl AsFd, name: &OsStr, gid: u32) -> Result<()> {
    set_owner(&dir, name, Owner { uid: 0, gid })?;
    set_mode(&dir, name, VOLUME_MODE)
}

/// The mode of a volume's directory.
pub const VOLUME_MODE: u32 = 0o2770;

/// Creates the directory `name` inside `parent`, with the owner and mode
/// given. Fails if the name exists, whatever it is.
pub fn create_dir(parent: impl AsFd, name: &OsStr, owner: Owner, mode: u32) -> Result<OwnedFd> {
    if !is_single_name(name) {
        return Err(refused(name, "is not a single name"));
    }
    let parent = parent.as_fd();
    rustix::fs::mkdirat(parent, name, Mode::from_bits_truncate(0o700)).map_err(|e| match e {
        Errno::EXIST => refused(name, "exists already"),
        e => failed("create the directory", name, e),
    })?;
    let made = || {
        reach(Point::Made, name)?;
        let dir = open_dir(parent, name)?;
        set_owner(&dir, name, owner)?;
        set_mode(&dir, name, mode)?;
        Ok(dir)
    };
    // One that is not what was asked for does not stay: the next attempt
    // would find the name taken. It is empty, or it is not removed.
    made().inspect_err(|_| {
        let _ = rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR);
    })
}

/// A moment at which a unit test acts as a hostile program would, or lets
/// a call fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum Point {
    /// `create_dir` made the directory and has not opened it.
    Made,
    /// A walk saw a directory of this name and is about to open it.
    BeforeOpen,
    /// A removal is about to move a directory of this name to the top.
    BeforeMove,
}

/// Runs the test's hook for this moment; outside unit tests nothing.
#[cfg(not(test))]
#[inline]
pub(crate) fn reach(_: Point, _: &OsStr) -> Result<()> {
    Ok(())
}

#[cfg(test)]
pub(crate) use hook::reach;

#[cfg(test)]
pub(crate) mod hook {
    use super::{OsStr, Point, Result};
    use std::cell::RefCell;

    type Hook = Box<dyn FnMut(Point, &OsStr) -> Result<()>>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// Runs `hook` at each [`Point`] this thread reaches from now on.
    pub(crate) fn set(hook: impl FnMut(Point, &OsStr) -> Result<()> + 'static) {
        HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    }

    pub(crate) fn reach(point: Point, name: &OsStr) -> Result<()> {
        let Some(mut hook) = HOOK.with(|h| h.borrow_mut().take()) else {
            return Ok(());
        };
        let result = hook(point, name);
        HOOK.with(|h| *h.borrow_mut() = Some(hook));
        result
    }
}

/// Opens the directory `name` inside `parent`, creating it first, with the
/// owner and mode given, when there is none. One that exists is not
/// changed.
pub fn ensure_dir(parent: impl AsFd, name: &OsStr, owner: Owner, mode: u32) -> Result<OwnedFd> {
    let parent = parent.as_fd();
    match stat_at(parent, name)? {
        Some(_) => open_dir(parent, name),
        None => create_dir(parent, name, owner, mode),
    }
}

/// The names in a directory, at most `limit` of them.
pub(crate) fn names(dir: BorrowedFd<'_>, limit: usize) -> Result<Vec<OsString>> {
    next_names(&mut listing(dir)?, limit)
}

fn unreadable(e: Errno) -> FileError {
    FileError::Failed(format!("cannot read a directory: {e}"))
}

/// The names in a directory, from the first, for [`next_names`].
fn listing(dir: BorrowedFd<'_>) -> Result<Dir> {
    Dir::read_from(dir).map_err(unreadable)
}

/// The next names of `listing`, at most `limit`; none at its end.
fn next_names(listing: &mut Dir, limit: usize) -> Result<Vec<OsString>> {
    let mut out = Vec::new();
    for entry in listing {
        let entry = entry.map_err(unreadable)?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        out.push(OsString::from_vec(name.to_vec()));
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

/// The entries of a directory with what each is, links not followed.
pub fn entries(dir: impl AsFd) -> Result<Vec<(OsString, Stat)>> {
    let dir = dir.as_fd();
    let mut out = Vec::new();
    for name in names(dir, usize::MAX)? {
        if let Some(stat) = stat_at(dir, &name)? {
            out.push((name, stat));
        }
    }
    Ok(out)
}

/// What a removal found in the tree. None of it stopped the removal; it is
/// reported so that it can be logged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Removal {
    /// Names removed, directories included.
    pub entries: u64,
    pub links: u64,
    /// Files with a set-user-id or set-group-id bit.
    pub set_id: u64,
    /// Files with more than one hard link.
    pub hard_links: u64,
    /// Sockets, pipes and devices.
    pub special: u64,
}

impl Removal {
    /// Whether the tree held anything a well-behaved program does not
    /// leave behind.
    pub fn suspicious(&self) -> bool {
        self.set_id + self.hard_links + self.special > 0
    }

    fn note(&mut self, stat: &Stat) {
        self.entries += 1;
        match file_type(stat) {
            FileType::Directory => {}
            FileType::Symlink => self.links += 1,
            FileType::RegularFile => {
                if stat.st_mode & 0o6000 != 0 {
                    self.set_id += 1;
                }
                if stat.st_nlink > 1 {
                    self.hard_links += 1;
                }
            }
            _ => self.special += 1,
        }
    }
}

/// Removes `name` inside `parent` and everything beneath it. Returns
/// `None` when there is no such name.
///
/// Only names are removed. No link is followed, no file is opened, and no
/// file's owner, mode or content is changed, inside the tree or outside.
pub fn remove_tree(parent: impl AsFd, name: &OsStr) -> Result<Option<Removal>> {
    remove_tree_until(parent, name, &|| false)
}

/// As [`remove_tree`], asking `stop` before each entry: when it says so,
/// the removal ends with an error, and a later one goes on from there.
pub fn remove_tree_until(
    parent: impl AsFd,
    name: &OsStr,
    stop: &dyn Fn() -> bool,
) -> Result<Option<Removal>> {
    if !is_single_name(name) {
        return Err(refused(name, "is not a single name"));
    }
    let parent = parent.as_fd();
    let Some(stat) = stat_at(parent, name)? else {
        return Ok(None);
    };
    let mut report = Removal::default();
    if file_type(&stat) != FileType::Directory {
        // A link or a file where the tree should be: the name goes, and
        // what a link points to stays.
        report.note(&stat);
        rustix::fs::unlinkat(parent, name, AtFlags::empty())
            .map_err(|e| failed("remove", name, e))?;
        return Ok(Some(report));
    }
    let top = open_dir(parent, name)?;
    let device = stat_fd(&top)?.st_dev;
    let mut moves = Moves::default();
    empty_dir(
        top.as_fd(),
        top.as_fd(),
        device,
        0,
        &mut report,
        &mut moves,
        stop,
    )?;
    report.entries += 1;
    rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR)
        .map_err(|e| failed("remove the directory", name, e))?;
    Ok(Some(report))
}

/// What a removal keeps of the directories it moves to the top.
#[derive(Default)]
struct Moves {
    /// How many names were removed or moved, in the whole tree.
    done: u64,
    /// Why the last one that could not be moved was not, in this pass over
    /// the whole tree: a quota that is used up, for example. The rest is
    /// removed first, which may be what makes room.
    refused: Option<FileError>,
}

/// Removes everything inside `dir`, which lies `depth` levels beneath
/// `top`.
fn empty_dir(
    dir: BorrowedFd<'_>,
    top: BorrowedFd<'_>,
    device: u64,
    depth: usize,
    report: &mut Removal,
    moves: &mut Moves,
    stop: &dyn Fn() -> bool,
) -> Result<()> {
    // Passes in a row that removed nothing. A name can be swapped between
    // looking and removing, which is tried again; a tree that something
    // keeps filling is given up on.
    let mut stalled = 0;
    let mut left = listing(dir)?;
    // Of this pass: whether there was anything, whether something of it is
    // gone, and what was done before it.
    let (mut found, mut progress, mut before) = (false, false, moves.done);
    loop {
        let batch = next_names(&mut left, BATCH)?;
        if batch.is_empty() {
            if !found {
                return Ok(());
            }
            if progress {
                stalled = 0;
            } else if moves.refused.is_some() && depth > 0 {
                // The rest of the tree first; the top then comes here again.
                return Ok(());
            } else {
                if moves.done == before
                    && let Some(e) = moves.refused.take()
                {
                    return Err(e);
                }
                stalled += 1;
                if stalled > 8 {
                    return Err(FileError::Failed(
                        "the tree does not get empty: something is still writing to it. Stop \
                         the units that use it and try again"
                            .to_owned(),
                    ));
                }
            }
            if depth == 0 {
                moves.refused = None;
            }
            left = listing(dir)?;
            (found, progress, before) = (false, false, moves.done);
            continue;
        }
        found = true;
        for name in &batch {
            if stop() {
                return Err(FileError::Failed(
                    "the removal stopped before its end: it took too long, or the call for it \
                     ended. Stop what still writes to the tree, and ask again: the removal \
                     goes on where it stopped"
                        .to_owned(),
                ));
            }
            let Some(stat) = stat_at(dir, name)? else {
                continue;
            };
            if file_type(&stat) != FileType::Directory {
                match rustix::fs::unlinkat(dir, name, AtFlags::empty()) {
                    Ok(()) => {
                        report.note(&stat);
                        moves.done += 1;
                        progress = true;
                    }
                    // Gone, or swapped for a directory: the next pass.
                    Err(Errno::NOENT | Errno::ISDIR) => {}
                    Err(e) => return Err(failed("remove", name, e)),
                }
                continue;
            }
            match rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR) {
                Ok(()) => {
                    report.note(&stat);
                    moves.done += 1;
                    progress = true;
                    continue;
                }
                Err(Errno::NOENT | Errno::NOTDIR) => continue,
                Err(Errno::NOTEMPTY | Errno::EXIST) => {}
                Err(e) => return Err(failed("remove the directory", name, e)),
            }
            if stat.st_dev != device {
                return Err(refused(
                    name,
                    "is on another filesystem: something is mounted inside the tree",
                ));
            }
            if depth >= MAX_REMOVE_DEPTH {
                // Too deep to hold one more open directory: move it to the
                // top, where a later pass finds it. Both ends of the move
                // are open descriptors inside the tree.
                match move_to_top(dir, name, top) {
                    Ok(()) => {
                        moves.done += 1;
                        progress = true;
                    }
                    // The other names first.
                    Err(e) => moves.refused = Some(e),
                }
                continue;
            }
            reach(Point::BeforeOpen, name)?;
            let child = match rustix::fs::openat(dir, name, DIR_FLAGS, Mode::empty()) {
                Ok(child) => child,
                // Swapped for a link or a file: the next pass removes it.
                Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => continue,
                Err(e) => return Err(failed("open the directory", name, e)),
            };
            if stat_fd(&child)?.st_dev != device {
                return Err(refused(
                    name,
                    "is on another filesystem: something is mounted inside the tree",
                ));
            }
            empty_dir(child.as_fd(), top, device, depth + 1, report, moves, stop)?;
            match rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR) {
                Ok(()) => {
                    report.note(&stat);
                    moves.done += 1;
                    progress = true;
                }
                // Moved away meanwhile, or filled again: the next pass.
                Err(Errno::NOENT | Errno::NOTDIR | Errno::NOTEMPTY | Errno::EXIST) => {}
                Err(e) => return Err(failed("remove the directory", name, e)),
            }
        }
    }
}

/// Moves the directory `name` of `dir` to the top, under a name that a
/// program that wrote the tree cannot have made before.
fn move_to_top(dir: BorrowedFd<'_>, name: &OsStr, top: BorrowedFd<'_>) -> Result<()> {
    reach(Point::BeforeMove, name)?;
    for _ in 0..16 {
        match rustix::fs::renameat(dir, name, top, openseat_shim::walk::removing_name()) {
            Ok(()) | Err(Errno::NOENT) => return Ok(()),
            // The new name is taken: another.
            Err(Errno::NOTEMPTY | Errno::EXIST | Errno::NOTDIR | Errno::ISDIR) => {}
            Err(e) => return Err(failed("move the directory", name, e)),
        }
    }
    Err(refused(name, "cannot be moved up for removal"))
}

/// Removes everything inside `dir` that does not belong to `keep`, and
/// leaves `dir` itself. Used on an instance's runtime directory, which the
/// instance can write to.
///
/// `listening` is the name of the socket the instance was told to listen
/// on. A socket of that name directly in `dir` is removed like everything
/// else but is not counted as `special`: R's httpuv and Streamlit leave
/// theirs behind when they are stopped, and so does every program that is
/// killed. Reporting it made each such stop look like an incident. A
/// socket anywhere else, and anything of that name that is not a socket,
/// is counted as before.
pub fn remove_foreign(dir: impl AsFd, keep: u32, listening: Option<&OsStr>) -> Result<Removal> {
    let dir = dir.as_fd();
    let mut total = Removal::default();
    for (name, stat) in entries(dir)? {
        if stat.st_uid == keep {
            continue;
        }
        if listening == Some(name.as_os_str()) && file_type(&stat) == FileType::Socket {
            match rustix::fs::unlinkat(dir, &name, AtFlags::empty()) {
                Ok(()) => {
                    total.entries += 1;
                    continue;
                }
                Err(Errno::NOENT) => continue,
                // Swapped for a directory since it was listed: removed and
                // counted below like any other tree.
                Err(Errno::ISDIR) => {}
                Err(e) => return Err(failed("remove", &name, e)),
            }
        }
        if let Some(removal) = remove_tree(dir, &name)? {
            total.entries += removal.entries;
            total.links += removal.links;
            total.set_id += removal.set_id;
            total.hard_links += removal.hard_links;
            total.special += removal.special;
        }
    }
    Ok(total)
}

/// The modes a hand-over leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Modes {
    /// Modes stay, except that the new owner can read and write: for a
    /// directory given to a build.
    OwnerWritable,
    /// Directories 0555; files 0555 if any execute bit was set, else 0444:
    /// for a built environment.
    ReadOnly,
}

impl Modes {
    fn dir(self, old: u32) -> u32 {
        match self {
            Modes::OwnerWritable => (old & 0o777) | 0o700,
            Modes::ReadOnly => 0o555,
        }
    }

    fn file(self, old: u32) -> u32 {
        match self {
            Modes::OwnerWritable => (old & 0o777) | 0o600,
            Modes::ReadOnly if old & 0o111 != 0 => 0o555,
            Modes::ReadOnly => 0o444,
        }
    }
}

/// Gives the tree `name` inside `parent` to `owner`. Returns how many
/// entries were changed.
///
/// Refuses, with nothing outside the tree touched, a tree that holds a
/// file with a set-user-id or set-group-id bit, a file with more than one
/// hard link, a socket, pipe or device, a mount point, or more than
/// `MAX_HAND_OVER_DEPTH` levels. A refusal can leave the tree partly
/// changed; the caller removes it.
///
/// Whoever could write to the tree must have been stopped first. The
/// checks and the changes are made on the same open file, so a name that
/// is swapped meanwhile cannot redirect a change; but a tree that is still
/// being written to can gain entries this walk does not see.
pub fn hand_over(parent: impl AsFd, name: &OsStr, owner: Owner, modes: Modes) -> Result<u64> {
    let top = open_dir(parent, name)?;
    let limits = GiveLimits {
        entries: MAX_HAND_OVER_ENTRIES,
        until: None,
    };
    let changed = hand_over_inside(&top, owner, modes, limits)?;
    hand_over_top(&top, name, owner, modes)?;
    Ok(changed + 1)
}

/// How many entries a hand-over may change, and until when it may take.
#[derive(Clone, Copy, Debug)]
pub struct GiveLimits {
    pub entries: u64,
    pub until: Option<Instant>,
}

/// Everything inside `top` of a [`hand_over`], and not `top` itself: until
/// [`hand_over_top`] nobody new gets to any of it.
pub fn hand_over_inside(
    top: &OwnedFd,
    owner: Owner,
    modes: Modes,
    limits: GiveLimits,
) -> Result<u64> {
    let device = stat_fd(top)?.st_dev;
    let mut changed = 0;
    hand_over_dir(top.as_fd(), device, owner, modes, 0, limits, &mut changed)?;
    Ok(changed)
}

/// The end of a [`hand_over`].
pub fn hand_over_top(top: &OwnedFd, name: &OsStr, owner: Owner, modes: Modes) -> Result<()> {
    let mode = stat_fd(top)?.st_mode;
    set_owner(top, name, owner)?;
    set_mode(top, name, modes.dir(mode))
}

/// The names in a directory that a build filled: one more than `left` at
/// most, and then the tree is refused.
fn names_within(dir: BorrowedFd<'_>, left: u64, allowed: u64) -> Result<Vec<OsString>> {
    let limit = usize::try_from(left).unwrap_or(usize::MAX);
    let names = names(dir, limit.saturating_add(1))?;
    if names.len() > limit {
        return Err(too_many(allowed));
    }
    Ok(names)
}

fn too_many(allowed: u64) -> FileError {
    FileError::Refused(format!(
        "the tree has more entries (files, directories and links) than the {allowed} that are \
         allowed"
    ))
}

/// Fails once the time of a long walk or copy is over.
fn in_time(until: Option<Instant>) -> Result<()> {
    if until.is_some_and(|until| Instant::now() >= until) {
        return Err(FileError::Failed(
            "the files were not done in the time that is given to them".to_owned(),
        ));
    }
    Ok(())
}

fn hand_over_dir(
    dir: BorrowedFd<'_>,
    device: u64,
    owner: Owner,
    modes: Modes,
    depth: usize,
    limits: GiveLimits,
    changed: &mut u64,
) -> Result<()> {
    if depth >= MAX_HAND_OVER_DEPTH {
        return Err(FileError::Refused(format!(
            "the tree is deeper than {MAX_HAND_OVER_DEPTH} directories"
        )));
    }
    let left = limits.entries.saturating_sub(*changed);
    for name in names_within(dir, left, limits.entries)? {
        in_time(limits.until)?;
        if *changed >= limits.entries {
            return Err(too_many(limits.entries));
        }
        *changed += 1;
        let name = name.as_os_str();
        let Some(hint) = stat_at(dir, name)? else {
            return Err(refused(
                name,
                "disappeared: the tree is still being changed",
            ));
        };
        match file_type(&hint) {
            FileType::Directory => {
                let child = open_dir(dir, name)?;
                let stat = stat_fd(&child)?;
                if stat.st_dev != device {
                    return Err(refused(name, "is a mount point"));
                }
                hand_over_dir(
                    child.as_fd(),
                    device,
                    owner,
                    modes,
                    depth + 1,
                    limits,
                    changed,
                )?;
                set_owner(&child, name, owner)?;
                set_mode(&child, name, modes.dir(stat.st_mode))?;
            }
            FileType::RegularFile => {
                // `NONBLOCK`, so that a pipe swapped in cannot hold the
                // helper; what was opened is looked at again below.
                let flags = OFlags::RDONLY
                    | OFlags::NOFOLLOW
                    | OFlags::NONBLOCK
                    | OFlags::NOCTTY
                    | OFlags::CLOEXEC;
                let file =
                    rustix::fs::openat(dir, name, flags, Mode::empty()).map_err(|e| match e {
                        Errno::LOOP => refused(name, "was swapped for a link"),
                        e => failed("open", name, e),
                    })?;
                let stat = stat_fd(&file)?;
                if file_type(&stat) != FileType::RegularFile {
                    return Err(refused(name, "was swapped for something else"));
                }
                if stat.st_mode & 0o6000 != 0 {
                    return Err(refused(name, "has a set-user-id or set-group-id bit"));
                }
                if stat.st_nlink != 1 {
                    return Err(refused(name, "has more than one hard link"));
                }
                set_owner(&file, name, owner)?;
                set_mode(&file, name, modes.file(stat.st_mode))?;
            }
            FileType::Symlink => {
                give_link(dir, name, owner)?;
            }
            _ => return Err(refused(name, "is a socket, a pipe or a device")),
        }
    }
    Ok(())
}

/// Gives a link to `owner`. The link itself changes owner; what it points to
/// is not looked at.
fn give_link(dir: BorrowedFd<'_>, name: &OsStr, owner: Owner) -> Result<()> {
    let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let link =
        rustix::fs::openat(dir, name, flags, Mode::empty()).map_err(|e| failed("open", name, e))?;
    if file_type(&stat_fd(&link)?) != FileType::Symlink {
        return Err(refused(name, "was swapped for something else"));
    }
    rustix::fs::chownat(
        &link,
        "",
        Some(Uid::from_raw(owner.uid)),
        Some(Gid::from_raw(owner.gid)),
        AtFlags::EMPTY_PATH,
    )
    .map_err(|e| failed("change the owner of", name, e))
}

/// What a tree may hold that is handed back with [`hand_back`].
#[derive(Clone, Copy, Debug)]
pub struct BackLimits {
    pub bytes: u64,
    pub entries: u64,
    /// A walk or a copy that is not done by then is a failure.
    pub until: Option<Instant>,
}

/// Gives the tree `name` inside `parent`, which the user `from` wrote, to
/// `owner`, and returns how many entries it has. Modes stay, except that the
/// new owner can read and write.
///
/// As [`hand_over`], but a file with a second hard link becomes a copy in
/// its place, because Cargo links the program it built to a second name. The
/// other name, which may lie outside the tree, keeps the file. Everything in
/// the tree must belong to `from`, and the tree may not pass `limits`. A
/// refusal can leave the tree partly changed; the caller does not use it.
///
/// Whoever could write to the tree must have been stopped first.
pub fn hand_back(
    parent: impl AsFd,
    name: &OsStr,
    from: Owner,
    owner: Owner,
    limits: BackLimits,
) -> Result<u64> {
    let top = open_dir(parent, name)?;
    let stat = stat_fd(&top)?;
    let mut back = Back {
        device: stat.st_dev,
        from,
        owner,
        bytes: 0,
        entries: 0,
        limits,
    };
    back.count(name, &stat)?;
    back.dir(top.as_fd(), 0)?;
    set_owner(&top, name, owner)?;
    set_mode(&top, name, Modes::OwnerWritable.dir(stat.st_mode))?;
    Ok(back.entries)
}

/// One [`hand_back`].
struct Back {
    device: u64,
    from: Owner,
    owner: Owner,
    bytes: u64,
    entries: u64,
    limits: BackLimits,
}

impl Back {
    /// Counts one entry, which must be the build's.
    fn count(&mut self, name: &OsStr, stat: &Stat) -> Result<()> {
        if stat.st_uid != self.from.uid {
            return Err(refused(name, "does not belong to the build's user"));
        }
        // What it has on the disk, or what a copy of it would take.
        let size = match file_type(stat) {
            FileType::RegularFile if stat.st_nlink > 1 => stat.st_size,
            _ => stat.st_blocks.saturating_mul(512),
        };
        self.bytes = self
            .bytes
            .saturating_add(u64::try_from(size).unwrap_or(u64::MAX));
        self.entries += 1;
        if self.bytes > self.limits.bytes || self.entries > self.limits.entries {
            return Err(FileError::Refused(format!(
                "the tree is larger than {} bytes or {} entries",
                self.limits.bytes, self.limits.entries
            )));
        }
        Ok(())
    }

    fn dir(&mut self, dir: BorrowedFd<'_>, depth: usize) -> Result<()> {
        if depth >= MAX_HAND_BACK_DEPTH {
            return Err(FileError::Refused(format!(
                "the tree is deeper than {MAX_HAND_BACK_DEPTH} directories"
            )));
        }
        let left = self.limits.entries.saturating_sub(self.entries);
        for name in names_within(dir, left, self.limits.entries)? {
            in_time(self.limits.until)?;
            let name = name.as_os_str();
            let Some(hint) = stat_at(dir, name)? else {
                return Err(refused(
                    name,
                    "disappeared: the tree is still being changed",
                ));
            };
            match file_type(&hint) {
                FileType::Directory => {
                    let child = open_dir(dir, name)?;
                    let stat = stat_fd(&child)?;
                    if stat.st_dev != self.device {
                        return Err(refused(name, "is a mount point"));
                    }
                    self.count(name, &stat)?;
                    self.dir(child.as_fd(), depth + 1)?;
                    set_owner(&child, name, self.owner)?;
                    set_mode(&child, name, Modes::OwnerWritable.dir(stat.st_mode))?;
                }
                FileType::RegularFile => {
                    let file = open_plain(dir, name)?;
                    let stat = stat_fd(&file)?;
                    if stat.st_mode & 0o6000 != 0 {
                        return Err(refused(name, "has a set-user-id or set-group-id bit"));
                    }
                    self.count(name, &stat)?;
                    let mode = Modes::OwnerWritable.file(stat.st_mode);
                    if stat.st_nlink > 1 {
                        self.copy_in_place(dir, name, file, &stat, mode)?;
                    } else {
                        set_owner(&file, name, self.owner)?;
                        set_mode(&file, name, mode)?;
                    }
                }
                FileType::Symlink => {
                    self.count(name, &hint)?;
                    give_link(dir, name, self.owner)?;
                }
                _ => return Err(refused(name, "is a socket, a pipe or a device")),
            }
        }
        Ok(())
    }

    /// Puts a copy of `file` in the place of its name, with its times, which
    /// say to Cargo that nothing changed.
    fn copy_in_place(
        &self,
        dir: BorrowedFd<'_>,
        name: &OsStr,
        file: OwnedFd,
        stat: &Stat,
        mode: u32,
    ) -> Result<()> {
        let size = copied_size(name, stat)?;
        let until = self.limits.until;
        let temporary = openseat_shim::walk::removing_name();
        let made = || {
            let copy = copy_to_new(
                file,
                dir,
                temporary.as_ref(),
                size,
                (self.owner, mode),
                until,
            )?;
            rustix::fs::futimens(
                &copy,
                &rustix::fs::Timestamps {
                    last_access: rustix::fs::Timespec {
                        tv_sec: stat.st_atime,
                        tv_nsec: stat.st_atime_nsec as _,
                    },
                    last_modification: rustix::fs::Timespec {
                        tv_sec: stat.st_mtime,
                        tv_nsec: stat.st_mtime_nsec as _,
                    },
                },
            )
            .map_err(|e| failed("set the times of", name, e))?;
            rustix::fs::renameat(dir, &temporary, dir, name).map_err(|e| failed("replace", name, e))
        };
        made().inspect_err(|_| {
            let _ = rustix::fs::unlinkat(dir, &temporary, AtFlags::empty());
        })
    }
}

/// Opens the regular file `name` inside `dir` for reading. A link and
/// anything else are refused.
fn open_plain(dir: BorrowedFd<'_>, name: &OsStr) -> Result<OwnedFd> {
    // `NONBLOCK`, so that a pipe swapped in cannot hold the helper.
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let file = rustix::fs::openat(dir, name, flags, Mode::empty()).map_err(|e| match e {
        Errno::LOOP => refused(name, "is a link"),
        e => failed("open", name, e),
    })?;
    if file_type(&stat_fd(&file)?) != FileType::RegularFile {
        return Err(refused(name, "is not a regular file"));
    }
    Ok(file)
}

/// How much larger than its blocks a file may be that is copied: a file
/// system can store less than a file has, by far less only when it is holes.
const PACKED: u64 = 4;
const SMALL_HOLES: u64 = 1 << 20;

/// The size of a file that is to be copied. One that is mostly holes is
/// refused: its copy would fill the disk.
fn copied_size(name: &OsStr, stat: &Stat) -> Result<u64> {
    let size = u64::try_from(stat.st_size).unwrap_or(u64::MAX);
    let stored = u64::try_from(stat.st_blocks)
        .unwrap_or(0)
        .saturating_mul(512);
    if size > stored.saturating_mul(PACKED).saturating_add(SMALL_HOLES) {
        return Err(refused(name, "is mostly holes"));
    }
    Ok(size)
}

/// Fails unless the disk of `dir` has room for `more` bytes beside what the
/// watch of a build keeps free ([`crate::watch::reserve_for`]).
fn room_for(dir: BorrowedFd<'_>, more: u64) -> Result<()> {
    let disk = rustix::fs::fstatvfs(dir)
        .map_err(|e| FileError::Failed(format!("cannot look at the disk: {e}")))?;
    let free = disk.f_bavail.saturating_mul(disk.f_frsize);
    let reserve = crate::watch::reserve_for(disk.f_blocks.saturating_mul(disk.f_frsize));
    if free < more.saturating_add(reserve) {
        return Err(FileError::Failed(
            "the disk has no room for a copy".to_owned(),
        ));
    }
    Ok(())
}

/// Copies the `size` bytes of `file` to the new file `name` of `dir`, of this
/// owner and mode. Refused when the disk has no room for it, and when the file
/// is of another size.
fn copy_to_new(
    file: OwnedFd,
    dir: BorrowedFd<'_>,
    name: &OsStr,
    size: u64,
    (owner, mode): (Owner, u32),
    until: Option<Instant>,
) -> Result<OwnedFd> {
    use std::io::{Read, Write};
    room_for(dir, size)?;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let copy = rustix::fs::openat(dir, name, flags, Mode::from_bits_truncate(0o600))
        .map_err(|e| failed("create", name, e))?;
    let (mut file, mut copy) = (std::fs::File::from(file), std::fs::File::from(copy));
    let io = |e: std::io::Error| FileError::Failed(format!("cannot copy a file: {e}"));
    let mut buffer = vec![0; usize::try_from(size.saturating_add(1).min(1 << 20)).unwrap_or(1)];
    let mut left = size;
    loop {
        in_time(until)?;
        let read = match file.read(&mut buffer) {
            Ok(read) => read,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(io(e)),
        };
        let more = read as u64;
        if more > left || (read == 0 && left > 0) {
            return Err(FileError::Refused(
                "a file changed while it was copied".to_owned(),
            ));
        }
        if read == 0 {
            break;
        }
        // Others write to the disk meanwhile.
        room_for(dir, more)?;
        copy.write_all(&buffer[..read]).map_err(io)?;
        left -= more;
    }
    set_owner(&copy, name, owner)?;
    set_mode(&copy, name, mode)?;
    Ok(copy.into())
}

/// Copies the regular files that the user `from` wrote into `to`, as files of
/// `owner`, mode 0600, named by a counter.
#[derive(Debug)]
pub struct PlainCopies<'a> {
    pub to: BorrowedFd<'a>,
    pub from: Owner,
    pub owner: Owner,
    /// How many files may still be copied, and how many were.
    pub files_left: usize,
    pub made: usize,
    /// How many bytes may still be copied, and how many of one file.
    pub bytes_left: u64,
    pub file_bytes: u64,
    /// A copy that is not done by then is a failure.
    pub until: Option<Instant>,
}

impl PlainCopies<'_> {
    /// Copies the files of `dir` whose names end with `suffix`. Everything
    /// else is left: a link, a pipe, a file of another user or with a second
    /// name, one that is too large or mostly holes, and what is past the count.
    pub fn take(&mut self, dir: BorrowedFd<'_>, suffix: &str) -> Result<()> {
        // Twice as many names as files: the rest may be something else, and a
        // build can make any number.
        for name in names(dir, self.files_left.saturating_mul(2))? {
            let name = name.as_os_str();
            if self.files_left == 0 {
                return Ok(());
            }
            if !name.as_bytes().ends_with(suffix.as_bytes()) {
                continue;
            }
            let Ok(file) = open_plain(dir, name) else {
                continue;
            };
            let stat = stat_fd(&file)?;
            let Ok(size) = copied_size(name, &stat) else {
                continue;
            };
            if stat.st_uid != self.from.uid
                || stat.st_nlink != 1
                || size > self.file_bytes.min(self.bytes_left)
            {
                continue;
            }
            let number = self.made.to_string();
            copy_to_new(
                file,
                self.to,
                number.as_ref(),
                size,
                (self.owner, 0o600),
                self.until,
            )?;
            self.bytes_left -= size;
            self.files_left -= 1;
            self.made += 1;
        }
        Ok(())
    }
}

/// Moves the directory `name` of `from` into the place of `to_name` in `to`,
/// in one step: where nothing is, or an empty directory. A link, a file and a
/// directory with something in it are refused and stay.
pub fn move_over_empty(
    from: impl AsFd,
    name: &OsStr,
    to: impl AsFd,
    to_name: &OsStr,
) -> Result<()> {
    rustix::fs::renameat(from, name, to, to_name).map_err(|e| match e {
        Errno::NOTEMPTY | Errno::EXIST | Errno::NOTDIR => {
            refused(to_name, "is there already and is not an empty directory")
        }
        e => failed("move the directory", name, e),
    })
}

/// Opens the regular file `name` inside `dir` for reading and returns it
/// with its content. Refuses a link, a file of another owner, a file with
/// more than one hard link, and a file larger than `max` bytes.
pub fn read_owned_file(
    dir: impl AsFd,
    name: &OsStr,
    owner_uid: u32,
    max: u64,
) -> Result<(std::fs::File, Vec<u8>)> {
    use std::os::unix::fs::FileExt;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
    let fd = rustix::fs::openat(dir, name, flags | OFlags::CLOEXEC, Mode::empty()).map_err(
        |e| match e {
            Errno::LOOP => refused(name, "is a link"),
            e => failed("open", name, e),
        },
    )?;
    let stat = stat_fd(&fd)?;
    if file_type(&stat) != FileType::RegularFile {
        return Err(refused(name, "is not a regular file"));
    }
    if stat.st_uid != owner_uid {
        return Err(refused(name, "does not belong to the Hub's user"));
    }
    if stat.st_nlink != 1 {
        return Err(refused(name, "has more than one hard link"));
    }
    let size = u64::try_from(stat.st_size).unwrap_or(u64::MAX);
    if size > max {
        return Err(refused(name, "is too large"));
    }
    let file = std::fs::File::from(fd);
    // Read by position, so that the descriptor still stands at the start
    // when it is handed on.
    let mut content = vec![0u8; size as usize];
    let mut done = 0;
    while done < content.len() {
        match file.read_at(&mut content[done..], done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) => {
                return Err(FileError::Failed(format!(
                    "cannot read `{}`: {e}",
                    name.to_string_lossy()
                )));
            }
        }
    }
    content.truncate(done);
    Ok((file, content))
}

/// Puts a new file `name` inside `dir` in place of whatever had the name,
/// holding `content`, owned by the helper (root) and readable by all,
/// writable by none (0444). What reads it later reads exactly these bytes:
/// the user that owns `dir` cannot change a file it does not own.
pub fn replace_with_own_file(dir: impl AsFd, name: &OsStr, content: &[u8]) -> Result<()> {
    use std::io::Write;
    if !is_single_name(name) {
        return Err(refused(name, "is not a single name"));
    }
    let dir = dir.as_fd();
    match rustix::fs::unlinkat(dir, name, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(e) => return Err(failed("remove", name, e)),
    }
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::openat(dir, name, flags, Mode::from_bits_truncate(0o400))
        .map_err(|e| failed("create", name, e))?;
    let mut file = std::fs::File::from(fd);
    file.write_all(content)
        .and_then(|()| file.sync_all())
        .map_err(|e| {
            FileError::Failed(format!("cannot write `{}`: {e}", name.to_string_lossy()))
        })?;
    set_mode(&file, name, 0o444)
}

/// Opens the log file `name` inside `dir` for appending, creating it when
/// there is none, and gives it to `owner` with mode 0600. Refuses a link
/// and a file with more than one hard link: output written by a unit must
/// not land in another file.
pub fn open_log(dir: impl AsFd, name: &OsStr, owner: Owner) -> Result<OwnedFd> {
    if !is_single_name(name) {
        return Err(refused(name, "is not a single name"));
    }
    let flags = OFlags::WRONLY
        | OFlags::APPEND
        | OFlags::CREATE
        | OFlags::NOFOLLOW
        | OFlags::NONBLOCK
        | OFlags::NOCTTY
        | OFlags::CLOEXEC;
    let fd = rustix::fs::openat(dir, name, flags, Mode::from_bits_truncate(0o600)).map_err(
        |e| match e {
            Errno::LOOP => refused(name, "is a link"),
            e => failed("open the log file", name, e),
        },
    )?;
    let stat = stat_fd(&fd)?;
    if file_type(&stat) != FileType::RegularFile {
        return Err(refused(name, "is not a regular file"));
    }
    if stat.st_nlink != 1 {
        return Err(refused(name, "has more than one hard link"));
    }
    if stat.st_mode & 0o6000 != 0 {
        return Err(refused(name, "has a set-user-id or set-group-id bit"));
    }
    set_owner(&fd, name, owner)?;
    set_mode(&fd, name, 0o600)?;
    Ok(fd)
}

/// The bytes of a POSIX access-control list that gives `uid` and the
/// owning user full access, and nobody else any.
fn acl_for(uid: u32) -> Vec<u8> {
    const VERSION: u32 = 2;
    const USER_OBJ: u16 = 0x01;
    const USER: u16 = 0x02;
    const GROUP_OBJ: u16 = 0x04;
    const MASK: u16 = 0x10;
    const OTHER: u16 = 0x20;
    const NO_ID: u32 = u32::MAX;
    let mut out = VERSION.to_le_bytes().to_vec();
    for (tag, perm, id) in [
        (USER_OBJ, 7u16, NO_ID),
        (USER, 7, uid),
        (GROUP_OBJ, 0, NO_ID),
        (MASK, 7, NO_ID),
        (OTHER, 0, NO_ID),
    ] {
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&perm.to_le_bytes());
        out.extend_from_slice(&id.to_le_bytes());
    }
    out
}

/// Arranges an instance's runtime directory so that the instance can
/// create its socket there and the Hub can connect to it. The instance's
/// unit must run with umask 007 (see `unit`): `bind` applies the umask to
/// a socket even where a default list exists, so with umask 022 the Hub
/// would be denied. Umask 007 opens nothing to others; the group of a
/// space's user holds that user alone.
///
/// *   the directory belongs to the Hub's user and the instance's group,
///     mode 1770: the instance can add names, and the sticky bit keeps it
///     from removing or replacing the Hub's files;
/// *   a default access-control list gives the Hub's user access to
///     whatever the instance creates there.
///
/// The directory must belong to the Hub's user already.
pub fn share_socket_dir(dir: impl AsFd, hub: Owner, instance_gid: u32) -> Result<()> {
    let dir = dir.as_fd();
    let name = OsStr::new("the runtime directory");
    let stat = stat_fd(dir)?;
    if file_type(&stat) != FileType::Directory {
        return Err(refused(name, "is not a directory"));
    }
    if stat.st_uid != hub.uid {
        return Err(refused(name, "does not belong to the Hub's user"));
    }
    set_owner(
        dir,
        name,
        Owner {
            uid: hub.uid,
            gid: instance_gid,
        },
    )?;
    set_mode(dir, name, 0o1770)?;
    rustix::fs::fsetxattr(
        dir,
        "system.posix_acl_default",
        &acl_for(hub.uid),
        XattrFlags::empty(),
    )
    .map_err(|e| {
        FileError::Failed(format!(
            "cannot set the access-control list of the runtime directory: {e}. The \
             filesystem of the runtime directory must support POSIX ACLs"
        ))
    })
}

/// Lets a build's user reach the socket of its proxy and nothing else.
///
/// The Hub made the directory, mode 0700, and bound the proxy's socket in
/// it with a mode open to all. This gives the directory to the Hub's user
/// and the build's group, mode 0750: the build can enter it and connect,
/// cannot add or remove a name, and no third user can enter. Only the
/// directory is changed, through its open descriptor; the socket's own
/// mode is the Hub's business, because a name in a directory of the Hub's
/// user could be swapped for a link at any moment.
///
/// The directory must belong to the Hub's user already and hold a socket
/// of the Hub's user under `socket`.
pub fn share_proxy_dir(dir: impl AsFd, socket: &OsStr, hub: Owner, build_gid: u32) -> Result<()> {
    let dir = dir.as_fd();
    let name = OsStr::new("the build's runtime directory");
    let stat = stat_fd(dir)?;
    if file_type(&stat) != FileType::Directory {
        return Err(refused(name, "is not a directory"));
    }
    if stat.st_uid != hub.uid {
        return Err(refused(name, "does not belong to the Hub's user"));
    }
    match stat_at(dir, socket)? {
        Some(found) if found.st_mode & 0o170_000 == 0o140_000 && found.st_uid == hub.uid => {}
        Some(_) => {
            return Err(refused(
                socket,
                "in the build's runtime directory is not a socket of the Hub's user",
            ));
        }
        None => {
            return Err(FileError::NotFound(format!(
                "the build's proxy has no socket `{}` in the build's runtime directory; the \
                 Hub binds it before it asks for the build",
                socket.to_string_lossy()
            )));
        }
    }
    set_owner(
        dir,
        name,
        Owner {
            uid: hub.uid,
            gid: build_gid,
        },
    )?;
    set_mode(dir, name, 0o750)
}

/// Lets the user of a unit reach its Hub socket and nothing else
/// (stage 2b, S2B-24).
///
/// The Hub made the directory, mode 0700, and bound the unit's Hub socket
/// in it with a mode open to all. This gives the directory to the Hub's
/// user and the space's group, mode 0750: the unit's user can enter it
/// and connect, cannot add, remove or rename a name in it, and no user of
/// another space can enter it. The unit sees it read-only besides. Only
/// the directory is changed, through its open descriptor.
///
/// The directory must belong to the Hub's user and hold a socket of the
/// Hub's user under `socket`.
pub fn share_hub_socket_dir(
    dir: impl AsFd,
    socket: &OsStr,
    hub: Owner,
    space_gid: u32,
) -> Result<()> {
    let dir = dir.as_fd();
    let name = OsStr::new("the unit's Hub socket directory");
    let stat = stat_fd(dir)?;
    if file_type(&stat) != FileType::Directory {
        return Err(refused(name, "is not a directory"));
    }
    if stat.st_uid != hub.uid {
        return Err(refused(name, "does not belong to the Hub's user"));
    }
    match stat_at(dir, socket)? {
        Some(found) if found.st_mode & 0o170_000 == 0o140_000 && found.st_uid == hub.uid => {}
        Some(_) => {
            return Err(refused(
                socket,
                "in the unit's Hub socket directory is not a socket of the Hub's user",
            ));
        }
        None => {
            return Err(FileError::NotFound(format!(
                "the unit's Hub socket directory has no socket `{}`; the Hub binds it before \
                 it asks for the unit",
                socket.to_string_lossy()
            )));
        }
    }
    set_owner(
        dir,
        name,
        Owner {
            uid: hub.uid,
            gid: space_gid,
        },
    )?;
    set_mode(dir, name, 0o750)
}

/// The owner as the shim's walk names it.
fn ids(owner: Owner) -> openseat_shim::walk::Ids {
    openseat_shim::walk::Ids {
        uid: owner.uid,
        gid: owner.gid,
    }
}

/// Gives every entry beneath the open directory `tree` that belongs to
/// `from` to `to`, and accepts one that is `to`'s already, for a move of a
/// space (C78). The top is not changed; see [`give_top`]. Returns how many
/// entries the tree holds beneath its top.
///
/// This is the shim's walk (`openseat_shim::walk::give_between`), the one
/// set of tree rules for both kinds, with what a move allows beyond them
/// (`Allow::MOVE`, C117(5)): `lchown` through a descriptor of each entry
/// that `fstat` checked, links kept as links and never followed, POSIX
/// ACLs removed, a file with several hard links given when every one of
/// its names lies in the tree, a socket given like any other entry; a
/// pipe or device, a set-user-id or set-group-id bit, a hard link with a
/// name outside the tree, a mount point, a name with a control character,
/// an extended attribute of the `user` or `trusted` namespace and an
/// entry of any other owner stop it. With `change` false nothing is
/// changed: the tree is only checked. `stop` is asked before each entry;
/// when it says true the walk ends there, and the same walk repeated
/// finishes it.
pub fn give_space_tree(
    tree: impl AsFd,
    from: Option<Owner>,
    to: Owner,
    change: bool,
    stop: &dyn Fn() -> bool,
) -> Result<u64> {
    use openseat_shim::walk::{Allow, GiveError};
    openseat_shim::walk::give_between(
        tree.as_fd(),
        from.map(ids),
        ids(to),
        change,
        Allow::MOVE,
        stop,
    )
    .map(|summary| summary.entries)
    .map_err(|error| match error {
        GiveError::Refused(refusal) => FileError::Refused(refusal.to_string()),
        GiveError::Stopped => FileError::Failed(
            "the walk stopped because the Hub's call ended; the same request asked again \
             finishes it"
                .to_owned(),
        ),
    })
}

/// Gives the open directory `top` to `to` if it belongs to `from`, accepts
/// it if it is `to`'s already, and refuses it otherwise.
pub fn give_top(top: impl AsFd, from: Option<Owner>, to: Owner) -> Result<()> {
    openseat_shim::walk::give_one(top.as_fd(), from.map(ids), ids(to))
        .map_err(|e| FileError::Refused(e.to_string()))
}

/// Whether the open directory holds no entry.
pub fn is_empty(dir: impl AsFd) -> Result<bool> {
    openseat_shim::walk::is_empty(dir.as_fd())
        .map_err(|e| FileError::Failed(format!("cannot read a directory: {e}")))
}

/// The rename that fails when the target exists, as the system has it.
/// [`place_new_with`] takes another in a test.
pub type NoReplace<'a> =
    &'a dyn Fn(BorrowedFd<'_>, &OsStr, BorrowedFd<'_>, &OsStr) -> rustix::io::Result<()>;

/// `renameat2` with `RENAME_NOREPLACE`.
pub fn rename_noreplace(
    from: BorrowedFd<'_>,
    name: &OsStr,
    to: BorrowedFd<'_>,
    to_name: &OsStr,
) -> rustix::io::Result<()> {
    rustix::fs::renameat_with(from, name, to, to_name, rustix::fs::RenameFlags::NOREPLACE)
}

/// A stand-in for [`rename_noreplace`] on a file system that does not
/// have the call, such as NFS or GlusterFS: "invalid", and nothing done.
pub fn rename_noreplace_unknown(
    _from: BorrowedFd<'_>,
    _name: &OsStr,
    _to: BorrowedFd<'_>,
    _to_name: &OsStr,
) -> rustix::io::Result<()> {
    Err(Errno::INVAL)
}

/// Puts `name` of `from` in place as `to_name` in `to`, both open
/// directories, and never replaces what is there (stage 5, C70).
///
/// Where the file system has the no-replace rename, that is the whole of
/// it. NFS and GlusterFS do not have it: the call fails as "invalid"
/// before anything is tried. Then:
///
/// *   a directory is renamed plainly, after the parent directory was
///     opened and the target was seen to be absent. A plain rename of a
///     directory fails on a target that holds something, and replaces
///     only an empty directory;
/// *   anything else, a single file, is placed with a hard link, which
///     fails when the name exists, and its old name is removed then.
///
/// A target that holds something is reported, and never removed.
pub fn place_new(from: impl AsFd, name: &OsStr, to: impl AsFd, to_name: &OsStr) -> Result<()> {
    place_new_with(&rename_noreplace, from, name, to, to_name)
}

/// [`place_new`] with the caller's no-replace rename.
pub fn place_new_with(
    noreplace: NoReplace<'_>,
    from: impl AsFd,
    name: &OsStr,
    to: impl AsFd,
    to_name: &OsStr,
) -> Result<()> {
    if !is_single_name(name) || !is_single_name(to_name) {
        return Err(refused(name, "is not a single name"));
    }
    let (from, to) = (from.as_fd(), to.as_fd());
    match noreplace(from, name, to, to_name) {
        Ok(()) => return Ok(()),
        Err(Errno::EXIST | Errno::NOTEMPTY) => return Err(refused(to_name, "exists already")),
        // The file system does not know the call.
        Err(Errno::INVAL) => {}
        Err(e) => return Err(failed("move", name, e)),
    }
    let Some(source) = stat_at(from, name)? else {
        return Err(failed("move", name, Errno::NOENT));
    };
    // The parent directory first: a name that another node made there is
    // then seen (C69).
    let parent = rustix::fs::openat(to, ".", DIR_FLAGS, Mode::empty())
        .map_err(|e| failed("open the directory of", to_name, e))?;
    if file_type(&source) != FileType::Directory {
        // One winner is certain for a hard link.
        rustix::fs::linkat(from, name, &parent, to_name, AtFlags::empty()).map_err(
            |e| match e {
                Errno::EXIST => refused(to_name, "exists already"),
                e => failed("link", name, e),
            },
        )?;
        return rustix::fs::unlinkat(from, name, AtFlags::empty())
            .map_err(|e| failed("remove the old name of", name, e));
    }
    if stat_at(&parent, to_name)?.is_some() {
        return Err(refused(to_name, "exists already"));
    }
    rustix::fs::renameat(from, name, &parent, to_name).map_err(|e| match e {
        Errno::EXIST | Errno::NOTEMPTY | Errno::NOTDIR => refused(to_name, "exists already"),
        e => failed("move", name, e),
    })
}

/// Removes the file `name` in `dir` if the helper (root) owns it; a
/// missing one is not an error.
pub fn remove_own_file(dir: impl AsFd, name: &OsStr) -> Result<()> {
    let dir = dir.as_fd();
    match stat_at(dir, name)? {
        None => Ok(()),
        Some(stat)
            if stat.st_uid != 0
                || FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile =>
        {
            Err(refused(name, "is not a file of the helper"))
        }
        Some(_) => match rustix::fs::unlinkat(dir, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(e) => Err(failed("remove", name, e)),
        },
    }
}

/// Removes the empty directory `name` in `parent`.
pub fn remove_empty_dir(parent: impl AsFd, name: &OsStr) -> Result<()> {
    if !is_single_name(name) {
        return Err(refused(name, "is not a single name"));
    }
    rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR).map_err(|e| match e {
        Errno::NOTEMPTY | Errno::EXIST => refused(name, "is not empty"),
        e => failed("remove the directory", name, e),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::path::PathBuf;

    /// However many names a directory has, so many are held at once, and the
    /// next ones follow. Mutations caught: no bound; each read from the start.
    #[test]
    fn a_removal_holds_a_bounded_number_of_names() {
        let root = tempfile::tempdir().unwrap();
        for n in 0..2 * BATCH + 10 {
            std::fs::write(root.path().join(n.to_string()), "").unwrap();
        }
        let dir = std::fs::File::open(root.path()).unwrap();
        let mut left = listing(dir.as_fd()).unwrap();
        let mut seen = std::collections::HashSet::new();
        for expected in [BATCH, BATCH, 10, 0] {
            let names = next_names(&mut left, BATCH).unwrap();
            assert_eq!(names.len(), expected);
            seen.extend(names);
        }
        assert_eq!(seen.len(), 2 * BATCH + 10);
    }

    /// These tests change owners, so they need root, as the helper does.
    fn root() {
        assert!(
            rustix::process::getuid().is_root(),
            "the helper's file tests must run as root: they change the owner of files"
        );
    }

    const HUB: Owner = Owner {
        uid: 60001,
        gid: 60001,
    };
    const USER: Owner = Owner {
        uid: 61200,
        gid: 61200,
    };

    fn name(text: &str) -> &OsStr {
        OsStr::new(text)
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn chown(path: &Path, owner: Owner) {
        std::os::unix::fs::lchown(path, Some(owner.uid), Some(owner.gid)).unwrap();
    }

    /// A file outside every tree, which nothing may change.
    struct Victim {
        _dir: tempfile::TempDir,
        path: PathBuf,
        dir: PathBuf,
    }

    impl Victim {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("shadow");
            std::fs::write(&path, b"root:secret-hash\n").unwrap();
            chmod(&path, 0o640);
            let inner = dir.path().join("etc");
            std::fs::create_dir(&inner).unwrap();
            std::fs::write(inner.join("passwd"), b"accounts\n").unwrap();
            Self {
                path,
                dir: inner,
                _dir: dir,
            }
        }

        /// Fails unless the file is exactly as it was made.
        fn assert_untouched(&self) {
            let meta = std::fs::symlink_metadata(&self.path).expect("the victim file is gone");
            assert_eq!(std::fs::read(&self.path).unwrap(), b"root:secret-hash\n");
            assert_eq!(meta.mode() & 0o7777, 0o640, "the victim's mode changed");
            assert_eq!(
                (meta.uid(), meta.gid()),
                (0, 0),
                "the victim's owner changed"
            );
            assert_eq!(
                std::fs::read(self.dir.join("passwd")).unwrap(),
                b"accounts\n"
            );
            let dir = std::fs::metadata(&self.dir).unwrap();
            assert_eq!((dir.uid(), dir.mode() & 0o7777), (0, 0o755));
        }
    }

    #[test]
    fn a_tree_is_removed_and_a_missing_one_is_reported_as_missing() {
        let dir = tempfile::tempdir().unwrap();
        let root_fd = open_root(dir.path()).unwrap();
        std::fs::create_dir_all(dir.path().join("t/a/b")).unwrap();
        std::fs::write(dir.path().join("t/a/b/f"), b"x").unwrap();
        std::fs::write(dir.path().join("t/g"), b"x").unwrap();
        std::fs::write(dir.path().join("sibling"), b"stays").unwrap();
        let removal = remove_tree(&root_fd, name("t")).unwrap().unwrap();
        assert_eq!(removal.entries, 5);
        assert!(!removal.suspicious());
        assert!(!dir.path().join("t").exists());
        assert_eq!(std::fs::read(dir.path().join("sibling")).unwrap(), b"stays");
        assert_eq!(remove_tree(&root_fd, name("t")).unwrap(), None);
    }

    #[test]
    fn removal_does_not_follow_planted_links() {
        root();
        let victim = Victim::new();
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("t");
        std::fs::create_dir_all(tree.join("sub")).unwrap();
        symlink(&victim.path, tree.join("to-file")).unwrap();
        symlink(&victim.dir, tree.join("to-dir")).unwrap();
        symlink(&victim.dir, tree.join("sub/to-dir")).unwrap();
        symlink("/", tree.join("to-root")).unwrap();
        symlink("../../..", tree.join("sub/up")).unwrap();
        symlink("nowhere", tree.join("dangling")).unwrap();
        let root_fd = open_root(dir.path()).unwrap();
        let removal = remove_tree(&root_fd, name("t")).unwrap().unwrap();
        assert_eq!(removal.links, 6);
        assert!(!tree.exists());
        victim.assert_untouched();
    }

    #[test]
    fn removal_takes_only_the_name_of_a_hard_link_to_an_outside_file() {
        root();
        let victim = Victim::new();
        let dir = tempfile::tempdir_in(victim.path.parent().unwrap()).unwrap();
        let tree = dir.path().join("t");
        std::fs::create_dir(&tree).unwrap();
        std::fs::hard_link(&victim.path, tree.join("planted")).unwrap();
        assert_eq!(std::fs::metadata(&victim.path).unwrap().nlink(), 2);
        let root_fd = open_root(dir.path()).unwrap();
        let removal = remove_tree(&root_fd, name("t")).unwrap().unwrap();
        assert_eq!(removal.hard_links, 1);
        assert!(removal.suspicious());
        assert_eq!(std::fs::metadata(&victim.path).unwrap().nlink(), 1);
        victim.assert_untouched();
    }

    #[test]
    fn removal_copes_with_set_id_files_special_files_and_unusual_modes_and_names() {
        root();
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("t");
        std::fs::create_dir_all(tree.join("locked/inner")).unwrap();
        std::fs::write(tree.join("suid"), b"#!/bin/sh\n").unwrap();
        chown(&tree.join("suid"), USER);
        chmod(&tree.join("suid"), 0o4755);
        std::fs::write(tree.join("sgid"), b"x").unwrap();
        chmod(&tree.join("sgid"), 0o2755);
        std::fs::write(tree.join("unreadable"), b"x").unwrap();
        chmod(&tree.join("unreadable"), 0o000);
        std::fs::write(tree.join("locked/inner/f"), b"x").unwrap();
        chown(&tree.join("locked/inner"), USER);
        chmod(&tree.join("locked/inner"), 0o000);
        chmod(&tree.join("locked"), 0o000);
        rustix::fs::mknodat(
            open_root(&tree).unwrap(),
            "pipe",
            FileType::Fifo,
            Mode::from_bits_truncate(0o666),
            0,
        )
        .unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(tree.join("socket")).unwrap();
        for odd in ["-rf", "new\nline", " ", "..."] {
            std::fs::write(tree.join(odd), b"x").unwrap();
        }
        use std::os::unix::ffi::OsStrExt;
        std::fs::write(tree.join(OsStr::from_bytes(b"not-utf8-\xff\xfe")), b"x").unwrap();

        let root_fd = open_root(dir.path()).unwrap();
        let removal = remove_tree(&root_fd, name("t")).unwrap().unwrap();
        assert_eq!(removal.set_id, 2);
        assert_eq!(removal.special, 2);
        assert!(removal.suspicious());
        assert!(!tree.exists());
    }

    /// Makes a chain of `depth` directories named `d` beneath `top`, with
    /// a file in each, and returns nothing: the chain is too long for a
    /// path.
    fn deep_chain(top: &OwnedFd, depth: usize) {
        let mut current = top.try_clone().unwrap();
        for _ in 0..depth {
            rustix::fs::mkdirat(&current, "d", Mode::from_bits_truncate(0o700)).unwrap();
            let file = rustix::fs::openat(
                &current,
                "f",
                OFlags::CREATE | OFlags::WRONLY,
                Mode::from_bits_truncate(0o600),
            )
            .unwrap();
            drop(file);
            current = open_dir(&current, name("d")).unwrap();
        }
    }

    #[test]
    fn a_tree_far_deeper_than_a_path_can_be_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("t")).unwrap();
        // A name the removal would use for moving is taken, by a full
        // directory.
        std::fs::create_dir_all(dir.path().join("t/.openseat-removing-1/x")).unwrap();
        let depth = 3000;
        deep_chain(&open_root(&dir.path().join("t")).unwrap(), depth);
        let root_fd = open_root(dir.path()).unwrap();
        let removal = remove_tree(&root_fd, name("t")).unwrap().unwrap();
        // The chain's directories and files, the taken name and its child,
        // and the top.
        assert_eq!(removal.entries, 2 * depth as u64 + 3);
        assert!(!dir.path().join("t").exists());
    }

    /// Renames `dir/name` until a listing of `dir` names it first.
    fn put_first(dir: &Path, name: &str) {
        let mut at = dir.join(name);
        for n in 0..20_000 {
            if std::fs::read_dir(dir)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path()
                == at
            {
                return;
            }
            let next = dir.join(format!("{name}-{n}"));
            std::fs::rename(&at, &next).unwrap();
            at = next;
        }
        panic!("no name comes first");
    }

    /// Files of the names that a removal gave what lies too deep, made by
    /// an app before, stopped every removal for ever.
    #[test]
    fn names_made_before_do_not_stop_a_removal() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("t");
        std::fs::create_dir(&tree).unwrap();
        for n in 1..=1100 {
            std::fs::write(tree.join(format!(".openseat-removing-{n}")), b"").unwrap();
        }
        std::fs::create_dir_all(tree.join("deep").join("d/".repeat(MAX_REMOVE_DEPTH + 9))).unwrap();
        put_first(&tree, "deep");
        let root_fd = open_root(dir.path()).unwrap();
        remove_tree(&root_fd, name("t")).unwrap().unwrap();
        assert!(!tree.exists());
    }

    /// A directory that cannot be moved up, as when a quota is used up,
    /// does not keep the rest: that may be what makes room. Only a pass
    /// that removes nothing ends the removal, with the reason.
    #[test]
    fn what_cannot_be_moved_does_not_keep_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("t");
        std::fs::create_dir_all(tree.join("deep").join("d/".repeat(MAX_REMOVE_DEPTH + 9))).unwrap();
        for n in 0..50 {
            std::fs::create_dir(tree.join(format!("dir{n}"))).unwrap();
            std::fs::write(tree.join(format!("dir{n}/file")), b"").unwrap();
        }
        put_first(&tree, "deep");
        let full = std::rc::Rc::new(std::cell::Cell::new(true));
        let now = full.clone();
        hook::set(move |point, _| match point {
            Point::BeforeMove if now.get() => Err(FileError::Failed("quota used up".to_owned())),
            _ => Ok(()),
        });
        let root_fd = open_root(dir.path()).unwrap();
        let e = remove_tree(&root_fd, name("t")).unwrap_err();
        assert!(e.to_string().contains("quota used up"), "{e}");
        assert_eq!(
            std::fs::read_dir(&tree).unwrap().count(),
            1,
            "the rest is gone"
        );
        // One failure, and then there is room.
        let calls = std::cell::Cell::new(0);
        hook::set(move |point, _| {
            if point == Point::BeforeMove {
                calls.set(calls.get() + 1);
            }
            match (point, calls.get()) {
                (Point::BeforeMove, 1) => Err(FileError::Failed("quota used up".to_owned())),
                _ => Ok(()),
            }
        });
        std::fs::write(tree.join("frees"), b"").unwrap();
        remove_tree(&root_fd, name("t")).unwrap().unwrap();
        assert!(!tree.exists());
    }

    /// More names that cannot be moved than one pass reads do not hide the
    /// others.
    #[test]
    fn many_that_cannot_be_moved_hide_no_other_name() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("t").join("d/".repeat(MAX_REMOVE_DEPTH));
        std::fs::create_dir_all(&deep).unwrap();
        for n in 0..300 {
            std::fs::write(deep.join(format!("f{n}")), b"").unwrap();
        }
        for n in 0..BATCH + 100 {
            std::fs::create_dir_all(deep.join(format!("d{n}/x"))).unwrap();
        }
        hook::set(|point, _| match point {
            Point::BeforeMove => Err(FileError::Failed("quota used up".to_owned())),
            _ => Ok(()),
        });
        let root_fd = open_root(dir.path()).unwrap();
        remove_tree(&root_fd, name("t")).unwrap_err();
        assert_eq!(std::fs::read_dir(&deep).unwrap().count(), BATCH + 100);
    }

    #[test]
    fn a_directory_with_more_names_than_one_pass_reads_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("t");
        std::fs::create_dir(&tree).unwrap();
        let count = BATCH + 500;
        for n in 0..count {
            std::fs::write(tree.join(format!("f{n}")), b"").unwrap();
        }
        let root_fd = open_root(dir.path()).unwrap();
        let removal = remove_tree(&root_fd, name("t")).unwrap().unwrap();
        assert_eq!(removal.entries, count as u64 + 1);
        assert!(!tree.exists());
    }

    #[test]
    fn removing_a_name_that_is_a_link_removes_the_link_only() {
        root();
        let victim = Victim::new();
        let dir = tempfile::tempdir().unwrap();
        symlink(&victim.dir, dir.path().join("t")).unwrap();
        let root_fd = open_root(dir.path()).unwrap();
        let removal = remove_tree(&root_fd, name("t")).unwrap().unwrap();
        assert_eq!((removal.entries, removal.links), (1, 1));
        assert!(std::fs::symlink_metadata(dir.path().join("t")).is_err());
        victim.assert_untouched();
    }

    #[test]
    fn a_directory_swapped_for_a_link_between_calls_is_not_followed() {
        root();
        let victim = Victim::new();
        let dir = tempfile::tempdir().unwrap();
        let root_fd = open_root(dir.path()).unwrap();
        std::fs::create_dir_all(dir.path().join("spaces/s")).unwrap();
        // The first call sees a real directory and keeps it open.
        let held = open_beneath(&root_fd, Path::new("spaces/s")).unwrap();

        // The attacker moves the directory away and puts a link there.
        std::fs::rename(dir.path().join("spaces"), dir.path().join("moved")).unwrap();
        symlink(victim.dir.parent().unwrap(), dir.path().join("spaces")).unwrap();

        // A second walk by name is refused at the link.
        for relative in ["spaces", "spaces/etc", "spaces/s"] {
            assert!(
                matches!(
                    open_beneath(&root_fd, Path::new(relative)),
                    Err(FileError::Refused(_))
                ),
                "{relative}"
            );
        }
        assert!(matches!(
            create_dir(&root_fd, name("spaces"), USER, 0o700),
            Err(FileError::Refused(_))
        ));
        assert!(matches!(
            hand_over(&root_fd, name("spaces"), USER, Modes::ReadOnly),
            Err(FileError::Refused(_))
        ));
        assert!(matches!(
            ensure_dir(&root_fd, name("spaces"), USER, 0o700),
            Err(FileError::Refused(_))
        ));
        // What was opened before the swap still means the real directory:
        // a directory made through it lands there, not in the victim.
        create_dir(&held, name("data"), USER, 0o700).unwrap();
        assert!(dir.path().join("moved/s/data").is_dir());
        assert!(!victim.dir.join("data").exists());
        assert!(!victim.dir.parent().unwrap().join("s").exists());
        // Removing the name removes the link.
        remove_tree(&root_fd, name("spaces")).unwrap().unwrap();
        assert!(std::fs::symlink_metadata(dir.path().join("spaces")).is_err());
        victim.assert_untouched();
    }

    #[test]
    fn paths_that_are_not_plain_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        let root_fd = open_root(dir.path()).unwrap();
        open_beneath(&root_fd, Path::new("a/b")).unwrap();
        for relative in ["..", "a/..", "a/../..", "/etc", "a/./b/../../.."] {
            assert!(
                matches!(
                    open_beneath(&root_fd, Path::new(relative)),
                    Err(FileError::Refused(_))
                ),
                "{relative}"
            );
        }
        for bad in ["", ".", "..", "a/b", "/"] {
            assert!(open_dir(&root_fd, name(bad)).is_err(), "{bad:?}");
            assert!(
                create_dir(&root_fd, name(bad), HUB, 0o700).is_err(),
                "{bad:?}"
            );
            assert!(remove_tree(&root_fd, name(bad)).is_err(), "{bad:?}");
            assert!(open_log(&root_fd, name(bad), HUB).is_err(), "{bad:?}");
        }
        assert!(dir.path().join("a/b").is_dir());
        assert!(matches!(
            open_beneath(&root_fd, Path::new("a/missing")),
            Err(FileError::NotFound(_))
        ));
    }

    #[test]
    fn a_directory_is_created_with_its_owner_and_mode_and_never_over_something() {
        root();
        let dir = tempfile::tempdir().unwrap();
        let root_fd = open_root(dir.path()).unwrap();
        create_dir(&root_fd, name("data"), USER, 0o700).unwrap();
        let meta = std::fs::metadata(dir.path().join("data")).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (USER.uid, USER.gid));
        assert_eq!(meta.mode() & 0o7777, 0o700);
        assert!(matches!(
            create_dir(&root_fd, name("data"), HUB, 0o755),
            Err(FileError::Refused(_))
        ));
        // One that exists is opened and left as it is.
        ensure_dir(&root_fd, name("data"), HUB, 0o755).unwrap();
        let meta = std::fs::metadata(dir.path().join("data")).unwrap();
        assert_eq!((meta.uid(), meta.mode() & 0o7777), (USER.uid, 0o700));
        ensure_dir(&root_fd, name("fresh"), HUB, 0o750).unwrap();
        let meta = std::fs::metadata(dir.path().join("fresh")).unwrap();
        assert_eq!((meta.uid(), meta.mode() & 0o7777), (HUB.uid, 0o750));
    }

    fn built_environment(dir: &Path) -> PathBuf {
        let tree = dir.join("env");
        std::fs::create_dir_all(tree.join("bin")).unwrap();
        std::fs::create_dir_all(tree.join("lib/pkg")).unwrap();
        std::fs::write(tree.join("bin/tool"), b"#!/bin/sh\n").unwrap();
        chmod(&tree.join("bin/tool"), 0o755);
        std::fs::write(tree.join("lib/pkg/mod.py"), b"x = 1\n").unwrap();
        chmod(&tree.join("lib/pkg/mod.py"), 0o600);
        chmod(&tree.join("lib/pkg"), 0o700);
        for path in ["", "bin", "bin/tool", "lib", "lib/pkg", "lib/pkg/mod.py"] {
            chown(&tree.join(path), USER);
        }
        tree
    }

    #[test]
    fn a_built_environment_is_handed_over_read_only() {
        root();
        let victim = Victim::new();
        let dir = tempfile::tempdir().unwrap();
        let tree = built_environment(dir.path());
        // An environment has links, for example to its interpreter.
        symlink(&victim.path, tree.join("bin/python")).unwrap();
        chown(&tree.join("bin/python"), USER);
        let root_fd = open_root(dir.path()).unwrap();
        assert_eq!(
            hand_over(&root_fd, name("env"), HUB, Modes::ReadOnly).unwrap(),
            7
        );
        for (path, mode) in [
            ("", 0o555),
            ("bin", 0o555),
            ("bin/tool", 0o555),
            ("lib", 0o555),
            ("lib/pkg", 0o555),
            ("lib/pkg/mod.py", 0o444),
        ] {
            let meta = std::fs::symlink_metadata(tree.join(path)).unwrap();
            assert_eq!((meta.uid(), meta.gid()), (HUB.uid, HUB.gid), "{path}");
            assert_eq!(meta.mode() & 0o7777, mode, "{path}");
        }
        // The link changed owner; what it points to did not change at all.
        let link = std::fs::symlink_metadata(tree.join("bin/python")).unwrap();
        assert!(link.file_type().is_symlink());
        assert_eq!(link.uid(), HUB.uid);
        victim.assert_untouched();
    }

    #[test]
    fn a_directory_is_handed_to_a_build_with_its_modes_kept() {
        root();
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("build");
        std::fs::create_dir_all(tree.join("project")).unwrap();
        std::fs::write(tree.join("project/uv.lock"), b"lock").unwrap();
        chmod(&tree.join("project/uv.lock"), 0o440);
        chmod(&tree.join("project"), 0o550);
        let root_fd = open_root(dir.path()).unwrap();
        hand_over(&root_fd, name("build"), USER, Modes::OwnerWritable).unwrap();
        let file = std::fs::metadata(tree.join("project/uv.lock")).unwrap();
        assert_eq!((file.uid(), file.mode() & 0o7777), (USER.uid, 0o640));
        let project = std::fs::metadata(tree.join("project")).unwrap();
        assert_eq!((project.uid(), project.mode() & 0o7777), (USER.uid, 0o750));
    }

    #[test]
    fn a_hand_over_refuses_set_id_files() {
        root();
        for bits in [0o4755, 0o2755, 0o6755, 0o4000] {
            let dir = tempfile::tempdir().unwrap();
            let tree = built_environment(dir.path());
            chmod(&tree.join("bin/tool"), bits);
            let root_fd = open_root(dir.path()).unwrap();
            let err = hand_over(&root_fd, name("env"), HUB, Modes::ReadOnly).unwrap_err();
            assert!(
                matches!(&err, FileError::Refused(m) if m.contains("set-user-id")),
                "{bits:o}: {err}"
            );
            // The file is not the Hub's, and keeps no privilege of root.
            let meta = std::fs::metadata(tree.join("bin/tool")).unwrap();
            assert_eq!(meta.uid(), USER.uid, "{bits:o}");
        }
    }

    #[test]
    fn a_hand_over_refuses_a_hard_link_and_leaves_the_outside_file_alone() {
        root();
        let victim = Victim::new();
        let dir = tempfile::tempdir_in(victim.path.parent().unwrap()).unwrap();
        let tree = built_environment(dir.path());
        std::fs::hard_link(&victim.path, tree.join("lib/planted")).unwrap();
        let root_fd = open_root(dir.path()).unwrap();
        let err = hand_over(&root_fd, name("env"), HUB, Modes::ReadOnly).unwrap_err();
        assert!(
            matches!(&err, FileError::Refused(m) if m.contains("hard link")),
            "{err}"
        );
        std::fs::remove_file(tree.join("lib/planted")).unwrap();
        victim.assert_untouched();
    }

    #[test]
    fn a_hand_over_refuses_special_files_and_trees_that_are_too_deep() {
        root();
        let dir = tempfile::tempdir().unwrap();
        let tree = built_environment(dir.path());
        rustix::fs::mknodat(
            open_root(&tree).unwrap(),
            "pipe",
            FileType::Fifo,
            Mode::from_bits_truncate(0o666),
            0,
        )
        .unwrap();
        let root_fd = open_root(dir.path()).unwrap();
        let err = hand_over(&root_fd, name("env"), HUB, Modes::ReadOnly).unwrap_err();
        assert!(
            matches!(&err, FileError::Refused(m) if m.contains("pipe")),
            "{err}"
        );

        let deep = tempfile::tempdir().unwrap();
        std::fs::create_dir(deep.path().join("env")).unwrap();
        deep_chain(
            &open_root(&deep.path().join("env")).unwrap(),
            MAX_HAND_OVER_DEPTH + 1,
        );
        let deep_fd = open_root(deep.path()).unwrap();
        let err = hand_over(&deep_fd, name("env"), HUB, Modes::ReadOnly).unwrap_err();
        assert!(
            matches!(&err, FileError::Refused(m) if m.contains("deeper")),
            "{err}"
        );
        // What was refused can still be removed.
        remove_tree(&deep_fd, name("env")).unwrap().unwrap();
    }

    const NO_END: BackLimits = BackLimits {
        bytes: 1 << 30,
        entries: 10_000,
        until: None,
    };

    /// What a build leaves is accepted by both walks or by neither.
    #[test]
    fn what_is_handed_back_can_be_handed_over_again() {
        root();
        for (depth, accepted) in [
            (MAX_HAND_BACK_DEPTH - 1, true),
            (MAX_HAND_BACK_DEPTH, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("build/target")).unwrap();
            let build = open_root(&dir.path().join("build")).unwrap();
            deep_chain(&open_dir(&build, name("target")).unwrap(), depth);
            let root_fd = open_root(dir.path()).unwrap();
            hand_over(&root_fd, name("build"), USER, Modes::OwnerWritable).ok();
            if !accepted {
                // As the build's own unit, which has no such limit.
                let all = std::process::Command::new("chown")
                    .args(["-R", &format!("{0}:{0}", USER.uid)])
                    .arg(dir.path().join("build"))
                    .status();
                assert!(all.unwrap().success());
            }
            let back = hand_back(&build, name("target"), USER, HUB, NO_END);
            assert_eq!(back.is_ok(), accepted, "{depth}: {back:?}");
            if accepted {
                hand_over(&root_fd, name("build"), USER, Modes::OwnerWritable).unwrap();
            }
        }
    }

    #[test]
    fn a_copy_is_not_of_holes_and_leaves_the_reserve_of_the_disk() {
        root();
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let root_fd = open_root(dir.path()).unwrap();
        let sparse = std::fs::File::create(target.join("sparse")).unwrap();
        sparse.set_len(64 << 20).unwrap();
        std::fs::hard_link(target.join("sparse"), dir.path().join("second")).unwrap();
        for file in ["", "sparse"] {
            chown(&target.join(file), USER);
        }
        let back = || hand_back(&root_fd, name("target"), USER, HUB, NO_END);
        let err = back().unwrap_err();
        assert!(
            matches!(&err, FileError::Refused(m) if m.contains("holes")),
            "{err}"
        );
        // So for an archive that a fetch left.
        std::fs::remove_file(dir.path().join("second")).unwrap();
        std::fs::create_dir(dir.path().join("to")).unwrap();
        let to = open_dir(&root_fd, name("to")).unwrap();
        let mut copies = PlainCopies {
            to: to.as_fd(),
            from: USER,
            owner: HUB,
            files_left: 9,
            made: 0,
            bytes_left: 1 << 40,
            file_bytes: 1 << 40,
            until: None,
        };
        let from = open_dir(&root_fd, name("target")).unwrap();
        copies.take(from.as_fd(), "sparse").unwrap();
        assert_eq!(copies.made, 0);

        // A file that fits, and only into what the watch keeps free.
        std::fs::write(target.join("sparse"), "x").unwrap();
        let disk = rustix::fs::fstatvfs(&root_fd).unwrap();
        let unit = disk.f_frsize;
        let reserve = crate::watch::reserve_for(disk.f_blocks * unit);
        let size = (disk.f_bavail * unit).saturating_sub(reserve / 2);
        let file = open_plain(from.as_fd(), name("sparse")).unwrap();
        let err = copy_to_new(file, to.as_fd(), name("c"), size, (HUB, 0o600), None).unwrap_err();
        assert!(err.to_string().contains("no room"), "{err}");
        assert!(!dir.path().join("to/c").exists());
    }

    #[test]
    fn a_walk_has_an_end_in_time_and_in_entries() {
        root();
        let dir = tempfile::tempdir().unwrap();
        let tree = built_environment(dir.path());
        let root_fd = open_root(dir.path()).unwrap();
        let top = open_dir(&root_fd, name("env")).unwrap();
        let over = Some(Instant::now());
        // Five entries, and the top.
        let back = |limits| hand_back(&root_fd, name("env"), USER, USER, limits);
        let give = |limits| hand_over_inside(&top, USER, Modes::OwnerWritable, limits);
        for (entries, until, word) in [(4, None, "entries"), (5, over, "time"), (5, None, "")] {
            for (walk, err) in [
                (
                    "back",
                    back(BackLimits {
                        entries: entries + 1,
                        until,
                        ..NO_END
                    })
                    .err(),
                ),
                ("over", give(GiveLimits { entries, until }).err()),
            ] {
                let text = err.map_or(String::new(), |e| e.to_string());
                assert_eq!(text.is_empty(), word.is_empty(), "{walk} {word}: {text}");
                assert!(text.contains(word), "{walk} {word}: {text}");
            }
        }
        let text = give(GiveLimits {
            entries: 4,
            until: None,
        })
        .unwrap_err()
        .to_string();
        assert!(text.contains("than the 4 that are allowed"), "{text}");
        // No more names are read than can be used.
        for n in 0..50 {
            std::fs::write(tree.join(format!("n{n}")), "").unwrap();
        }
        assert_eq!(names(top.as_fd(), 4).unwrap().len(), 4);
        assert!(names_within(top.as_fd(), 51, 51).is_err());
        assert_eq!(names_within(top.as_fd(), 52, 52).unwrap().len(), 52);
        // A copy ends in time too.
        let file = open_plain(top.as_fd(), name("n1")).unwrap();
        let err = copy_to_new(file, top.as_fd(), name("c"), 0, (HUB, 0o600), over).unwrap_err();
        assert!(err.to_string().contains("time"), "{err}");
    }

    #[test]
    fn an_environment_file_is_read_only_if_it_is_the_hubs_own_regular_file() {
        root();
        let victim = Victim::new();
        let dir = tempfile::tempdir_in(victim.path.parent().unwrap()).unwrap();
        let root_fd = open_root(dir.path()).unwrap();
        let path = dir.path().join("env");
        std::fs::write(&path, b"A=1\0").unwrap();
        chown(&path, HUB);
        let (file, content) = read_owned_file(&root_fd, name("env"), HUB.uid, 100).unwrap();
        assert_eq!(content, b"A=1\0");
        // The descriptor still stands at the start, for whoever gets it.
        let mut again = Vec::new();
        std::io::Read::read_to_end(&mut &file, &mut again).unwrap();
        assert_eq!(again, b"A=1\0");

        let refused = |why: &str| {
            let err = read_owned_file(&root_fd, name("env"), HUB.uid, 100).unwrap_err();
            assert!(
                matches!(&err, FileError::Refused(m) if m.contains(why)),
                "{err}"
            );
        };
        // Another owner.
        chown(&path, USER);
        refused("does not belong");
        // Too large.
        chown(&path, HUB);
        std::fs::write(&path, vec![b'A'; 101]).unwrap();
        refused("too large");
        // A link to a file only root may read.
        std::fs::remove_file(&path).unwrap();
        symlink(&victim.path, &path).unwrap();
        chown(&path, HUB);
        refused("is a link");
        // A hard link to it.
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(&victim.path, &path).unwrap();
        let err = read_owned_file(&root_fd, name("env"), 0, 100).unwrap_err();
        assert!(
            matches!(&err, FileError::Refused(m) if m.contains("hard link")),
            "{err}"
        );
        std::fs::remove_file(&path).unwrap();
        // A pipe does not hold the helper.
        rustix::fs::mknodat(
            &root_fd,
            "env",
            FileType::Fifo,
            Mode::from_bits_truncate(0o600),
            0,
        )
        .unwrap();
        chown(&path, HUB);
        refused("not a regular file");
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(
            read_owned_file(&root_fd, name("env"), HUB.uid, 100),
            Err(FileError::NotFound(_))
        ));
        victim.assert_untouched();
    }

    #[test]
    fn a_log_file_is_the_hubs_and_is_never_a_link() {
        root();
        let victim = Victim::new();
        let dir = tempfile::tempdir_in(victim.path.parent().unwrap()).unwrap();
        let root_fd = open_root(dir.path()).unwrap();
        let path = dir.path().join("a.log");

        let fd = open_log(&root_fd, name("a.log"), HUB).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (HUB.uid, HUB.gid));
        assert_eq!(meta.mode() & 0o7777, 0o600);
        rustix::io::write(&fd, b"first\n").unwrap();
        // An existing log is appended to and made private again.
        chmod(&path, 0o666);
        let fd = open_log(&root_fd, name("a.log"), HUB).unwrap();
        rustix::io::write(&fd, b"second\n").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first\nsecond\n");
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o7777, 0o600);

        // A link to a root-owned file where the log should be.
        symlink(&victim.path, dir.path().join("b.log")).unwrap();
        let err = open_log(&root_fd, name("b.log"), HUB).unwrap_err();
        assert!(
            matches!(&err, FileError::Refused(m) if m.contains("is a link")),
            "{err}"
        );
        // A dangling link must not create its target either.
        symlink(victim.dir.join("created"), dir.path().join("c.log")).unwrap();
        assert!(open_log(&root_fd, name("c.log"), HUB).is_err());
        assert!(!victim.dir.join("created").exists());
        // A hard link to it.
        std::fs::hard_link(&victim.path, dir.path().join("d.log")).unwrap();
        let err = open_log(&root_fd, name("d.log"), HUB).unwrap_err();
        assert!(
            matches!(&err, FileError::Refused(m) if m.contains("hard link")),
            "{err}"
        );
        std::fs::remove_file(dir.path().join("d.log")).unwrap();
        victim.assert_untouched();
    }

    #[test]
    fn only_what_is_not_the_hubs_is_removed_from_a_runtime_directory() {
        root();
        let victim = Victim::new();
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        for hub_file in ["env", "meta.json"] {
            std::fs::write(run.join(hub_file), b"x").unwrap();
            chown(&run.join(hub_file), HUB);
        }
        std::fs::create_dir_all(run.join("junk/deep")).unwrap();
        std::fs::write(run.join("junk/deep/f"), b"x").unwrap();
        chown(&run.join("junk"), USER);
        chmod(&run.join("junk"), 0o000);
        symlink(&victim.path, run.join("link")).unwrap();
        chown(&run.join("link"), USER);
        let _socket = std::os::unix::net::UnixListener::bind(run.join("s")).unwrap();
        chown(&run.join("s"), USER);

        let removal = remove_foreign(open_root(run).unwrap(), HUB.uid, None).unwrap();
        assert_eq!(removal.entries, 5);
        // Nobody said the instance listens there: the socket is reported.
        assert_eq!(removal.special, 1);
        let mut left: Vec<_> = std::fs::read_dir(run)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["env", "meta.json"]);
        victim.assert_untouched();
    }

    #[test]
    fn the_socket_an_instance_listened_on_is_removed_without_being_reported() {
        root();
        let name = OsStr::new("s");
        let clean = |run: &Path| remove_foreign(open_root(run).unwrap(), HUB.uid, Some(name));

        // What httpuv and Streamlit leave when they are stopped.
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path();
        let _socket = std::os::unix::net::UnixListener::bind(run.join("s")).unwrap();
        chown(&run.join("s"), USER);
        let removal = clean(run).unwrap();
        assert_eq!(removal.entries, 1);
        assert!(!removal.suspicious(), "{removal:?}");
        assert!(!run.join("s").exists());

        // The name excuses a socket and nothing else: not a pipe, not a
        // set-id file, not a directory that holds a socket.
        let pipe = |path: &Path| {
            let made = std::process::Command::new("mkfifo").arg(path).status();
            assert!(made.unwrap().success());
            chown(path, USER);
        };
        pipe(&run.join("s"));
        let removal = clean(run).unwrap();
        assert_eq!((removal.entries, removal.special), (1, 1));

        std::fs::write(run.join("s"), b"x").unwrap();
        chown(&run.join("s"), USER);
        chmod(&run.join("s"), 0o4755);
        let removal = clean(run).unwrap();
        assert_eq!((removal.entries, removal.set_id), (1, 1));

        std::fs::create_dir(run.join("s")).unwrap();
        let _inner = std::os::unix::net::UnixListener::bind(run.join("s/s")).unwrap();
        for path in ["s/s", "s"] {
            chown(&run.join(path), USER);
        }
        let removal = clean(run).unwrap();
        assert_eq!((removal.entries, removal.special), (2, 1));

        // A socket under any other name is still reported, beside the
        // expected one.
        let _own = std::os::unix::net::UnixListener::bind(run.join("s")).unwrap();
        let _other = std::os::unix::net::UnixListener::bind(run.join("other")).unwrap();
        for path in ["s", "other"] {
            chown(&run.join(path), USER);
        }
        let removal = clean(run).unwrap();
        assert_eq!((removal.entries, removal.special), (2, 1));
        assert!(removal.suspicious());

        // The Hub's own file of that name is kept, as every file of the Hub.
        std::fs::write(run.join("s"), b"x").unwrap();
        chown(&run.join("s"), HUB);
        assert_eq!(clean(run).unwrap().entries, 0);
        assert!(run.join("s").exists());
    }

    /// Runs Python as another user. The tests that need two more users to
    /// act are the only ones that start a program.
    fn python_as(user: Owner, code: &str, arg: &Path, more: &str) -> std::process::Output {
        use std::os::unix::process::CommandExt;
        std::process::Command::new("python3")
            .args(["-c", code])
            .arg(arg)
            .arg(more)
            .uid(user.uid)
            .gid(user.gid)
            .output()
            .expect("these tests need `python3` on the path")
    }

    #[test]
    fn the_hub_can_connect_to_a_socket_the_instance_made_with_a_normal_umask() {
        root();
        let outer = tempfile::Builder::new()
            .prefix("osh")
            .tempdir_in("/tmp")
            .unwrap();
        // Other users must be able to pass through to the directory.
        chmod(outer.path(), 0o711);
        let run = outer.path().join("run");
        std::fs::create_dir(&run).unwrap();
        chown(&run, HUB);
        chmod(&run, 0o700);
        std::fs::write(run.join("env"), b"SECRET=1\0").unwrap();
        chown(&run.join("env"), HUB);
        chmod(&run.join("env"), 0o600);

        share_socket_dir(open_root(&run).unwrap(), HUB, USER.gid).unwrap();
        let meta = std::fs::metadata(&run).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (HUB.uid, USER.gid));
        assert_eq!(meta.mode() & 0o7777, 0o1770);

        // The instance, with the unit's umask of 007, binds its socket; it
        // can neither read nor remove nor replace the Hub's environment
        // file. It also binds one with umask 022, to show why the unit's
        // umask matters.
        let bind = "\
import os, socket, sys
d = sys.argv[1]
os.umask(0o022)
socket.socket(socket.AF_UNIX).bind(d + '/strict')
os.umask(0o007)
s = socket.socket(socket.AF_UNIX)
s.bind(d + '/s')
for attempt in (lambda: open(d + '/env').read(),
                lambda: os.unlink(d + '/env'),
                lambda: os.rename(d + '/s2', d + '/env')):
    open(d + '/s2', 'w').close()
    try:
        attempt()
        sys.exit('the instance got at the environment file')
    except PermissionError:
        pass
os.unlink(d + '/s2')
";
        let out = python_as(USER, bind, &run, "");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(std::fs::read(run.join("env")).unwrap(), b"SECRET=1\0");
        let socket = std::fs::metadata(run.join("s")).unwrap();
        assert_eq!(socket.uid(), USER.uid);
        // Others have no access to the socket at all.
        assert_eq!(socket.mode() & 0o007, 0);

        // The Hub's user can open the socket: `connect` gets past the
        // permission check. Nobody listens, so it is refused, not denied.
        let connect = "\
import socket, sys
s = socket.socket(socket.AF_UNIX)
try:
    s.connect(sys.argv[1] + '/' + sys.argv[2])
except ConnectionRefusedError:
    sys.exit(0)
except PermissionError:
    sys.exit(13)
sys.exit(1)
";
        let hub = python_as(HUB, connect, &run, "s");
        assert_eq!(hub.status.code(), Some(0), "the Hub cannot open the socket");
        // MEASURED HERE (Linux 6.18): `bind` applies the umask before the
        // list is applied, so with umask 022 the list's mask loses its
        // write bit and the Hub is denied. The list alone is not enough;
        // the unit's `UMask=0007` is part of the arrangement.
        let strict = python_as(HUB, connect, &run, "strict");
        assert_eq!(strict.status.code(), Some(13));
        // Another space's user cannot even reach it.
        let other = Owner {
            uid: 61201,
            gid: 61201,
        };
        let stranger = python_as(other, connect, &run, "s");
        assert_eq!(stranger.status.code(), Some(13), "another user got through");
        // The Hub's user can clear the directory afterwards.
        let clear = "\
import os, sys
d = sys.argv[1]
for name in os.listdir(d):
    os.unlink(d + '/' + name)
";
        let out = python_as(HUB, clear, &run, "");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn a_runtime_directory_of_another_owner_is_not_shared() {
        root();
        let dir = tempfile::tempdir().unwrap();
        chown(dir.path(), USER);
        let before = std::fs::metadata(dir.path()).unwrap().mode();
        let err = share_socket_dir(open_root(dir.path()).unwrap(), HUB, USER.gid).unwrap_err();
        assert!(matches!(err, FileError::Refused(_)));
        let after = std::fs::metadata(dir.path()).unwrap();
        assert_eq!((after.mode(), after.gid()), (before, USER.gid));
    }

    /// Both ways of putting in place: with the no-replace rename, and
    /// on a file system that answers "invalid" to it (C70).
    fn ways() -> [(&'static str, NoReplace<'static>); 2] {
        [
            ("the no-replace rename", &rename_noreplace),
            ("without the no-replace rename", &rename_noreplace_unknown),
        ]
    }

    #[test]
    fn a_tree_is_put_in_place_on_an_absent_name_with_and_without_the_no_replace_rename() {
        for (way, noreplace) in ways() {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = (dir.path().join("from"), dir.path().join("to"));
            std::fs::create_dir_all(from.join("tree/inner")).unwrap();
            std::fs::write(from.join("tree/inner/file"), b"kept").unwrap();
            std::fs::create_dir(&to).unwrap();
            place_new_with(
                noreplace,
                open_root(&from).unwrap(),
                name("tree"),
                open_root(&to).unwrap(),
                name("placed"),
            )
            .unwrap_or_else(|e| panic!("{way}: {e}"));
            assert!(!from.join("tree").exists(), "{way}");
            assert_eq!(
                std::fs::read(to.join("placed/inner/file")).unwrap(),
                b"kept",
                "{way}"
            );
        }
    }

    #[test]
    fn a_name_that_holds_something_is_never_replaced_and_nothing_is_removed() {
        for (way, noreplace) in ways() {
            let dir = tempfile::tempdir().unwrap();
            let (from, to) = (dir.path().join("from"), dir.path().join("to"));
            std::fs::create_dir_all(from.join("tree")).unwrap();
            std::fs::write(from.join("tree/mine"), b"mine").unwrap();
            std::fs::write(from.join("single"), b"single").unwrap();
            // A directory that holds a file, an empty directory seen
            // before the rename, and a file.
            std::fs::create_dir_all(to.join("full")).unwrap();
            std::fs::write(to.join("full/theirs"), b"theirs").unwrap();
            std::fs::create_dir(to.join("empty")).unwrap();
            std::fs::write(to.join("file"), b"file").unwrap();
            for source in ["tree", "single"] {
                for target in ["full", "empty", "file"] {
                    let err = place_new_with(
                        noreplace,
                        open_root(&from).unwrap(),
                        name(source),
                        open_root(&to).unwrap(),
                        name(target),
                    )
                    .unwrap_err();
                    assert!(
                        matches!(&err, FileError::Refused(m) if m.contains("exists already")),
                        "{way}, {source} onto {target}: {err}"
                    );
                }
            }
            // Nothing was removed or changed on either side.
            assert_eq!(std::fs::read(from.join("tree/mine")).unwrap(), b"mine");
            assert_eq!(std::fs::read(from.join("single")).unwrap(), b"single");
            assert_eq!(std::fs::read(to.join("full/theirs")).unwrap(), b"theirs");
            assert!(to.join("empty").is_dir(), "{way}");
            assert_eq!(std::fs::read(to.join("file")).unwrap(), b"file", "{way}");
        }
    }

    #[test]
    fn a_single_file_is_put_in_place_by_a_hard_link_without_the_no_replace_rename() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        std::fs::create_dir(&from).unwrap();
        std::fs::create_dir(&to).unwrap();
        std::fs::write(from.join("single"), b"single").unwrap();
        symlink("/nonexistent/target", from.join("link")).unwrap();
        let inode = std::fs::metadata(from.join("single")).unwrap().ino();
        // The plain rename is never reached for a file: with a rename
        // that would replace, a second file on the same name is refused.
        for (source, target) in [("single", "placed"), ("link", "placed-link")] {
            place_new_with(
                &rename_noreplace_unknown,
                open_root(&from).unwrap(),
                name(source),
                open_root(&to).unwrap(),
                name(target),
            )
            .unwrap();
            assert!(std::fs::symlink_metadata(from.join(source)).is_err());
        }
        let placed = std::fs::metadata(to.join("placed")).unwrap();
        assert_eq!((placed.ino(), placed.nlink()), (inode, 1));
        assert_eq!(std::fs::read(to.join("placed")).unwrap(), b"single");
        assert_eq!(
            std::fs::read_link(to.join("placed-link")).unwrap(),
            Path::new("/nonexistent/target"),
            "a link is placed as a link, and is not followed"
        );
        std::fs::write(from.join("second"), b"second").unwrap();
        let err = place_new_with(
            &rename_noreplace_unknown,
            open_root(&from).unwrap(),
            name("second"),
            open_root(&to).unwrap(),
            name("placed"),
        )
        .unwrap_err();
        assert!(matches!(err, FileError::Refused(_)), "{err}");
        assert_eq!(std::fs::read(to.join("placed")).unwrap(), b"single");
        assert_eq!(std::fs::read(from.join("second")).unwrap(), b"second");
    }

    #[test]
    fn putting_in_place_takes_single_names_and_reports_a_missing_source() {
        let dir = tempfile::tempdir().unwrap();
        let top = open_root(dir.path()).unwrap();
        for (way, noreplace) in ways() {
            for (source, target) in [("a/b", "c"), ("a", "../c"), ("..", "c"), ("a", "")] {
                let err =
                    place_new_with(noreplace, &top, name(source), &top, name(target)).unwrap_err();
                assert!(matches!(err, FileError::Refused(_)), "{way}: {err}");
            }
            let err = place_new_with(noreplace, &top, name("absent"), &top, name("c")).unwrap_err();
            assert!(matches!(err, FileError::NotFound(_)), "{way}: {err}");
        }
    }

    /// A directory swapped for a link between the look at it and its
    /// opening: the link is removed, and what it points to stays.
    #[test]
    fn a_directory_swapped_right_before_it_is_opened_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("kept"), b"x").unwrap();
        let tree = dir.path().join("t");
        std::fs::create_dir_all(tree.join("sub")).unwrap();
        std::fs::write(tree.join("sub/file"), b"x").unwrap();
        let swapped = std::rc::Rc::new(std::cell::Cell::new(false));
        let (seen, target) = (swapped.clone(), outside.clone());
        hook::set(move |point, name| {
            if (point, name) == (Point::BeforeOpen, OsStr::new("sub")) && !seen.replace(true) {
                std::fs::remove_dir_all(tree.join("sub")).unwrap();
                symlink(&target, tree.join("sub")).unwrap();
            }
            Ok(())
        });
        let root_fd = open_root(dir.path()).unwrap();
        remove_tree(&root_fd, OsStr::new("t")).unwrap().unwrap();
        assert!(swapped.get(), "the hook ran");
        assert!(outside.join("kept").exists(), "the link was followed");
        assert!(!dir.path().join("t").exists());
    }

    #[test]
    fn a_directory_that_cannot_be_finished_does_not_stay() {
        root();
        let dir = tempfile::tempdir().unwrap();
        let root_fd = open_root(dir.path()).unwrap();
        hook::set(|_, _| Err(FileError::Failed("no descriptor left".to_owned())));
        assert!(create_dir(&root_fd, OsStr::new("d"), USER, 0o700).is_err());
        assert!(!dir.path().join("d").exists());
        hook::set(|_, _| Ok(()));
        create_dir(&root_fd, OsStr::new("d"), USER, 0o700).unwrap();
    }
}
