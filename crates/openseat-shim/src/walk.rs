//! The tree rules, and removing and finishing a tree, without following a
//! link.
//!
//! The rules are the helper's (C77): a tree may hold directories, regular
//! files and symbolic links, and nothing else. It is refused, naming the
//! entry, when it holds a socket, a pipe or a device, a file with a
//! set-user-id or set-group-id bit, a file with more than one hard link, a
//! mount point, a name with a control character (a newline among them),
//! or more levels, entries or bytes than its [`Limits`] allow. A symbolic
//! link is kept as a link: it is counted, never followed, and what it
//! points to is never looked at.
//!
//! How each guarantee is kept:
//!
//! *   Every directory is opened relative to its already open parent with
//!     `openat(O_DIRECTORY | O_NOFOLLOW | O_NONBLOCK)`: a link swapped in
//!     for a directory is refused by the kernel (`ELOOP` or `ENOTDIR`),
//!     and the opened directory is compared by device and inode with what
//!     `statat(AT_SYMLINK_NOFOLLOW)` saw.
//! *   What an entry is comes from `statat(AT_SYMLINK_NOFOLLOW)` on the
//!     parent's descriptor. A socket, pipe or device is refused from that
//!     alone and never opened, so a pipe cannot block a walk.
//! *   A regular file that must be opened (to read it or change its mode)
//!     is opened with `O_NOFOLLOW | O_NONBLOCK | O_NOCTTY`, and the open
//!     file is looked at again with `fstat`: a pipe swapped in opens
//!     without blocking and is refused.
//! *   Names are read with `getdents` through rustix's `Dir`, one directory
//!     at a time: memory grows with the depth of the tree, which is
//!     bounded, never with the number of entries.
//! *   A removal only removes names (`unlinkat`), never opens a file, and
//!     holds at most [`MAX_REMOVE_DEPTH`] directories open: a deeper
//!     directory is first moved to the top of the tree with `renameat`
//!     between two open directories.

pub use crate::{Limits, Refusal, Summary};

use crate::names;
use rustix::fs::{AtFlags, Dir, FileType, Gid, Mode, OFlags, Stat, Uid};
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;

/// How many open directories a removal holds at most.
pub const MAX_REMOVE_DEPTH: usize = 32;

pub(crate) const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

/// How a regular file of a tree is opened for reading.
pub(crate) const FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY)
    .union(OFlags::CLOEXEC);

/// Limits that are no limit, but for the depth.
pub(crate) const UNLIMITED: Limits = Limits {
    max_bytes: u64::MAX,
    max_entries: u64::MAX,
    max_depth: crate::DEPTH_CEILING,
};

pub(crate) fn file_type(stat: &Stat) -> FileType {
    FileType::from_raw_mode(stat.st_mode)
}

pub(crate) fn size_of(stat: &Stat) -> u64 {
    u64::try_from(stat.st_size).unwrap_or(u64::MAX)
}

fn same_file(a: &Stat, b: &Stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}

/// What an accepted entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// A directory, before what is in it.
    Enter,
    /// The same directory, after what is in it.
    Leave,
    File,
    Link,
}

/// One accepted entry, as a walk gives it to its visitor.
pub(crate) struct Entry<'a> {
    pub kind: Kind,
    /// The directory that holds it.
    pub parent: BorrowedFd<'a>,
    pub name: &'a [u8],
    /// Its names from the top of the tree, its own last.
    pub path: &'a [Vec<u8>],
    /// What `statat` saw.
    pub stat: &'a Stat,
    /// A directory's own open descriptor.
    pub dir: Option<BorrowedFd<'a>>,
}

impl Entry<'_> {
    pub(crate) fn shown(&self) -> String {
        show(self.path)
    }

    pub(crate) fn refuse(&self, reason: impl Into<String>) -> Refusal {
        Refusal::new(self.shown(), reason)
    }
}

pub(crate) fn show(path: &[Vec<u8>]) -> String {
    let parts: Vec<&[u8]> = path.iter().map(Vec::as_slice).collect();
    names::show_path(&parts)
}

struct Walk<'f> {
    limits: Limits,
    device: u64,
    path: Vec<Vec<u8>>,
    summary: Summary,
    visit: &'f mut dyn FnMut(&Entry<'_>) -> Result<(), Refusal>,
}

/// Walks the tree by the rules, giving every accepted entry to `visit`:
/// a directory before and after what it holds.
pub(crate) fn visit(
    tree: BorrowedFd<'_>,
    limits: Limits,
    visit: &mut dyn FnMut(&Entry<'_>) -> Result<(), Refusal>,
) -> Result<Summary, Refusal> {
    let top = rustix::fs::fstat(tree)
        .map_err(|e| Refusal::new("", format!("cannot look at the tree: {e}")))?;
    if file_type(&top) != FileType::Directory {
        return Err(Refusal::new("", "the tree is not a directory"));
    }
    let mut walk = Walk {
        limits,
        device: top.st_dev,
        path: Vec::new(),
        summary: Summary::default(),
        visit,
    };
    walk.dir(tree, 0)?;
    Ok(walk.summary)
}

impl Walk<'_> {
    fn refuse(&self, reason: impl Into<String>) -> Refusal {
        Refusal::new(show(&self.path), reason)
    }

    fn dir(&mut self, dir: BorrowedFd<'_>, depth: u32) -> Result<(), Refusal> {
        let mut names =
            Dir::read_from(dir).map_err(|e| self.refuse(format!("cannot be read: {e}")))?;
        while let Some(entry) = names.read() {
            let entry = entry.map_err(|e| self.refuse(format!("cannot be read: {e}")))?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            self.path.push(name.to_vec());
            let result = self.one(dir, depth + 1);
            self.path.pop();
            result?;
        }
        Ok(())
    }

    fn one(&mut self, parent: BorrowedFd<'_>, depth: u32) -> Result<(), Refusal> {
        let Some(name) = self.path.last().cloned() else {
            return Err(self.refuse("has no name"));
        };
        if depth > self.limits.depth() {
            return Err(self.refuse(format!(
                "is deeper than the {} levels allowed",
                self.limits.depth()
            )));
        }
        if self.summary.entries >= self.limits.max_entries {
            return Err(self.refuse(format!(
                "is one entry more than the {} allowed",
                self.limits.max_entries
            )));
        }
        if names::has_control(&name) {
            return Err(self.refuse("has a control character in its name"));
        }
        let stat = match rustix::fs::statat(parent, name.as_slice(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return Err(self.refuse("disappeared while the tree was read")),
            Err(e) => return Err(self.refuse(format!("cannot be looked at: {e}"))),
        };
        self.summary.entries += 1;
        self.summary.depth = self.summary.depth.max(depth);
        match file_type(&stat) {
            FileType::Directory => {
                if stat.st_dev != self.device {
                    return Err(self.refuse("is a mount point"));
                }
                let child = rustix::fs::openat(parent, name.as_slice(), DIR_FLAGS, Mode::empty())
                    .map_err(|e| match e {
                    Errno::LOOP | Errno::NOTDIR | Errno::NOENT => {
                        self.refuse("was swapped for something else while the tree was read")
                    }
                    e => self.refuse(format!("cannot be opened: {e}")),
                })?;
                let opened = rustix::fs::fstat(&child)
                    .map_err(|e| self.refuse(format!("cannot be looked at: {e}")))?;
                if !same_file(&stat, &opened) {
                    return Err(
                        self.refuse("was swapped for something else while the tree was read")
                    );
                }
                self.summary.directories += 1;
                self.give(Kind::Enter, parent, &name, &stat, Some(child.as_fd()))?;
                self.dir(child.as_fd(), depth)?;
                self.give(Kind::Leave, parent, &name, &stat, Some(child.as_fd()))
            }
            FileType::RegularFile => {
                if stat.st_mode & 0o6000 != 0 {
                    return Err(self.refuse("has a set-user-id or set-group-id bit"));
                }
                if stat.st_nlink != 1 {
                    return Err(self.refuse("has more than one hard link"));
                }
                let bytes = self.summary.bytes.saturating_add(size_of(&stat));
                if bytes > self.limits.max_bytes {
                    return Err(self.refuse(format!(
                        "makes the tree larger than the {} bytes allowed",
                        self.limits.max_bytes
                    )));
                }
                self.summary.bytes = bytes;
                self.summary.files += 1;
                self.give(Kind::File, parent, &name, &stat, None)
            }
            FileType::Symlink => {
                self.summary.links += 1;
                self.give(Kind::Link, parent, &name, &stat, None)
            }
            _ => Err(self.refuse("is a socket, a pipe or a device")),
        }
    }

    fn give(
        &mut self,
        kind: Kind,
        parent: BorrowedFd<'_>,
        name: &[u8],
        stat: &Stat,
        dir: Option<BorrowedFd<'_>>,
    ) -> Result<(), Refusal> {
        let entry = Entry {
            kind,
            parent,
            name,
            path: &self.path,
            stat,
            dir,
        };
        (self.visit)(&entry)
    }
}

/// Checks the tree by the rules and says what it holds. Changes nothing
/// and opens no file but directories.
pub fn check(tree: BorrowedFd<'_>, limits: Limits) -> Result<Summary, Refusal> {
    visit(tree, limits, &mut |_| Ok(()))
}

/// Opens a regular file of the tree that a walk accepted, for reading,
/// and checks that it is still that file.
pub(crate) fn open_file(entry: &Entry<'_>) -> Result<OwnedFd, Refusal> {
    let file = rustix::fs::openat(entry.parent, entry.name, FILE_FLAGS, Mode::empty()).map_err(
        |e| match e {
            Errno::LOOP | Errno::NOENT => {
                entry.refuse("was swapped for something else while the tree was read")
            }
            e => entry.refuse(format!("cannot be opened: {e}")),
        },
    )?;
    let stat =
        rustix::fs::fstat(&file).map_err(|e| entry.refuse(format!("cannot be looked at: {e}")))?;
    if file_type(&stat) != FileType::RegularFile || !same_file(&stat, entry.stat) {
        return Err(entry.refuse("was swapped for something else while the tree was read"));
    }
    if stat.st_mode & 0o6000 != 0 {
        return Err(entry.refuse("has a set-user-id or set-group-id bit"));
    }
    if stat.st_nlink != 1 {
        return Err(entry.refuse("has more than one hard link"));
    }
    Ok(file)
}

/// The mode of a finished tree: directories 0555; files 0555 when any
/// execute bit was set, else 0444.
fn read_only_mode(kind: Kind, old: u32) -> u32 {
    match kind {
        Kind::File if old & 0o111 == 0 => 0o444,
        _ => 0o555,
    }
}

/// Makes the tree, the top included, the caller's own and read-only:
/// directories 0555, files 0555 or 0444, links the caller's (what they
/// point to is not looked at). Refuses, before changing anything, a tree
/// that breaks the rules; a tree that is changed meanwhile can be refused
/// part way, and the caller removes it.
pub fn make_read_only(tree: BorrowedFd<'_>) -> io::Result<()> {
    check(tree, UNLIMITED).map_err(io::Error::other)?;
    let uid = rustix::process::geteuid();
    let gid = rustix::process::getegid();
    let give = |fd: BorrowedFd<'_>, mode: u32| -> rustix::io::Result<()> {
        rustix::fs::fchown(fd, Some(uid), Some(gid))?;
        rustix::fs::fchmod(fd, Mode::from_bits_truncate(mode))
    };
    visit(tree, UNLIMITED, &mut |entry| match entry.kind {
        Kind::Enter => Ok(()),
        Kind::Leave => {
            let Some(dir) = entry.dir else {
                return Err(entry.refuse("was not opened"));
            };
            give(dir, 0o555).map_err(|e| entry.refuse(format!("cannot be changed: {e}")))
        }
        Kind::File => {
            let file = open_file(entry)?;
            give(file.as_fd(), read_only_mode(Kind::File, entry.stat.st_mode))
                .map_err(|e| entry.refuse(format!("cannot be changed: {e}")))
        }
        Kind::Link => rustix::fs::chownat(
            entry.parent,
            entry.name,
            Some(uid),
            Some(gid),
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(|e| entry.refuse(format!("cannot be changed: {e}"))),
    })
    .map_err(io::Error::other)?;
    give(tree, 0o555).map_err(io::Error::from)
}

/// Gives every entry of the tree, the top included, to `uid` and `gid`,
/// changing no mode. Links themselves change owner; what they point to
/// is not looked at. Refuses a tree that breaks the rules.
pub fn give_to(tree: BorrowedFd<'_>, uid: u32, gid: u32) -> io::Result<()> {
    let (uid, gid) = (Uid::from_raw(uid), Gid::from_raw(gid));
    visit(tree, UNLIMITED, &mut |entry| {
        let changed = match entry.kind {
            Kind::Enter => return Ok(()),
            Kind::Leave => match entry.dir {
                Some(dir) => rustix::fs::fchown(dir, Some(uid), Some(gid)),
                None => return Err(entry.refuse("was not opened")),
            },
            Kind::File => {
                let file = open_file(entry)?;
                rustix::fs::fchown(&file, Some(uid), Some(gid))
            }
            Kind::Link => rustix::fs::chownat(
                entry.parent,
                entry.name,
                Some(uid),
                Some(gid),
                AtFlags::SYMLINK_NOFOLLOW,
            ),
        };
        changed.map_err(|e| entry.refuse(format!("cannot be given: {e}")))
    })
    .map_err(io::Error::other)?;
    rustix::fs::fchown(tree, Some(uid), Some(gid)).map_err(io::Error::from)
}

fn failed(what: &str, name: &[u8], e: Errno) -> io::Error {
    io::Error::new(
        io::Error::from(e).kind(),
        format!("cannot {what} `{}`: {e}", names::show(name)),
    )
}

/// Whether the directory holds no entry.
pub fn is_empty(dir: BorrowedFd<'_>) -> io::Result<bool> {
    let mut names = Dir::read_from(dir)?;
    while let Some(entry) = names.read() {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Removes `name` inside `parent` and everything beneath it; a name that
/// is not there is not an error. Only names are removed: no link is
/// followed, no file is opened, nothing outside the tree is changed. A
/// mount point inside the tree is refused.
pub fn remove(parent: BorrowedFd<'_>, name: &OsStr) -> io::Result<()> {
    let bytes = names::os(name);
    if !names::is_single(bytes) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{}` is not a single name", names::show(bytes)),
        ));
    }
    let stat = match rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Ok(()),
        Err(e) => return Err(failed("look at", bytes, e)),
    };
    if file_type(&stat) != FileType::Directory {
        return match rustix::fs::unlinkat(parent, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(e) => Err(failed("remove", bytes, e)),
        };
    }
    let top = rustix::fs::openat(parent, name, DIR_FLAGS, Mode::empty())
        .map_err(|e| failed("open the directory", bytes, e))?;
    let device = rustix::fs::fstat(&top)?.st_dev;
    let mut moved = 0u64;
    empty(top.as_fd(), top.as_fd(), device, 0, &mut moved)?;
    match rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(failed("remove the directory", bytes, e)),
    }
}

/// Removes everything inside the directory `dir`, and leaves `dir`.
pub fn empty_dir(dir: BorrowedFd<'_>) -> io::Result<()> {
    let device = rustix::fs::fstat(dir)?.st_dev;
    let mut moved = 0u64;
    empty(dir, dir, device, 0, &mut moved)
}

/// How many names are read from a directory in one pass of a removal.
const BATCH: usize = 4096;

fn batch(dir: BorrowedFd<'_>) -> io::Result<Vec<OsString>> {
    let mut out = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        out.push(OsString::from_vec(name.to_vec()));
        if out.len() >= BATCH {
            break;
        }
    }
    Ok(out)
}

/// The algorithm of the helper's `files::remove_tree`, which this
/// follows: passes over the directory until it is empty, a directory
/// deeper than `MAX_REMOVE_DEPTH` moved to the top first.
fn empty(
    dir: BorrowedFd<'_>,
    top: BorrowedFd<'_>,
    device: u64,
    depth: usize,
    moved: &mut u64,
) -> io::Result<()> {
    // Passes in a row that removed nothing: a tree that something keeps
    // filling is given up on.
    let mut stalled = 0;
    loop {
        let names = batch(dir)?;
        if names.is_empty() {
            return Ok(());
        }
        let mut progress = false;
        for name in &names {
            let bytes = names::os(name);
            let stat = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(Errno::NOENT) => continue,
                Err(e) => return Err(failed("look at", bytes, e)),
            };
            if file_type(&stat) != FileType::Directory {
                match rustix::fs::unlinkat(dir, name, AtFlags::empty()) {
                    Ok(()) => progress = true,
                    // Gone, or swapped for a directory: the next pass.
                    Err(Errno::NOENT | Errno::ISDIR) => {}
                    Err(e) => return Err(failed("remove", bytes, e)),
                }
                continue;
            }
            match rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR) {
                Ok(()) => {
                    progress = true;
                    continue;
                }
                Err(Errno::NOENT | Errno::NOTDIR) => continue,
                Err(Errno::NOTEMPTY | Errno::EXIST) => {}
                Err(e) => return Err(failed("remove the directory", bytes, e)),
            }
            if stat.st_dev != device {
                return Err(io::Error::other(format!(
                    "`{}` is a mount point inside the tree",
                    names::show(bytes)
                )));
            }
            if depth >= MAX_REMOVE_DEPTH {
                move_to_top(dir, name, top, moved)?;
                progress = true;
                continue;
            }
            let child = match rustix::fs::openat(dir, name, DIR_FLAGS, Mode::empty()) {
                Ok(child) => child,
                // Swapped for a link or a file: the next pass removes it.
                Err(Errno::NOENT | Errno::LOOP | Errno::NOTDIR) => continue,
                Err(e) => return Err(failed("open the directory", bytes, e)),
            };
            if rustix::fs::fstat(&child)?.st_dev != device {
                return Err(io::Error::other(format!(
                    "`{}` is a mount point inside the tree",
                    names::show(bytes)
                )));
            }
            empty(child.as_fd(), top, device, depth + 1, moved)?;
            match rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR) {
                Ok(()) => progress = true,
                Err(Errno::NOENT | Errno::NOTDIR | Errno::NOTEMPTY | Errno::EXIST) => {}
                Err(e) => return Err(failed("remove the directory", bytes, e)),
            }
        }
        if progress {
            stalled = 0;
        } else {
            stalled += 1;
            if stalled > 8 {
                return Err(io::Error::other(
                    "the tree does not get empty: something is still writing to it",
                ));
            }
        }
    }
}

fn move_to_top(
    dir: BorrowedFd<'_>,
    name: &OsStr,
    top: BorrowedFd<'_>,
    moved: &mut u64,
) -> io::Result<()> {
    for _ in 0..1024 {
        *moved += 1;
        let fresh = format!(".openseat-removing-{moved}");
        match rustix::fs::renameat(dir, name, top, fresh.as_str()) {
            Ok(()) | Err(Errno::NOENT) => return Ok(()),
            // The fresh name is taken: the next one.
            Err(Errno::NOTEMPTY | Errno::EXIST | Errno::NOTDIR | Errno::ISDIR) => {}
            Err(e) => return Err(failed("move the directory", names::os(name), e)),
        }
    }
    Err(io::Error::other(format!(
        "`{}` cannot be moved up to be removed",
        names::show(names::os(name))
    )))
}
