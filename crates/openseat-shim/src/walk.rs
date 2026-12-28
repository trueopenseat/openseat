//! The tree rules, and removing and finishing a tree, without following a
//! link.
//!
//! The rules are the helper's (C77): a tree may hold directories, regular
//! files and symbolic links, and nothing else. It is refused, naming the
//! entry, when it holds a socket, a pipe or a device, a file with a
//! set-user-id or set-group-id bit, a file or link with more than one hard link, a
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
//! *   A link is given another owner through a descriptor of the link
//!     itself (`O_PATH | O_NOFOLLOW`), checked with `fstat` to be the link
//!     that was seen, and `fchownat(AT_EMPTY_PATH)`: never by its name
//!     again.
//! *   A finished tree and a tree given to another user lose their POSIX
//!     ACLs (`system.posix_acl_access`, `system.posix_acl_default`), as
//!     the helper's hand-over does; an entry with an extended attribute
//!     in the `user` or `trusted` namespace is refused. Attributes of the
//!     `security` namespace are the system's (SELinux labels) and are kept.
//! *   Only the helper's move of a space asks for more ([`Allow::MOVE`],
//!     C117): a file with more than one hard link is accepted when the
//!     tree holds every one of its names (at most
//!     [`MAX_LINKED_FILES`] such files), and a socket with one name is
//!     given like any other entry. A link or a socket with a second name
//!     is refused for every caller (C118(3)). Archives, finished trees and maintenance keep the
//!     rules above: an archive cannot carry either, and a finished tree
//!     has no use for them.

pub use crate::{Limits, Refusal, Summary};

use crate::RefusalKind;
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

/// Whether `name` in `parent` is the root of a mount, as `statx` says
/// (`STATX_ATTR_MOUNT_ROOT`): this sees a bind mount from the same file
/// system too, which a compare of devices does not. Where the kernel does
/// not say (before Linux 5.8), false: the compare of devices stays.
pub(crate) fn is_mount_root(parent: BorrowedFd<'_>, name: &[u8]) -> bool {
    use rustix::fs::{StatxAttributes, StatxFlags};
    match rustix::fs::statx(
        parent,
        name,
        AtFlags::SYMLINK_NOFOLLOW,
        StatxFlags::BASIC_STATS,
    ) {
        Ok(x) => {
            x.stx_attributes_mask.contains(StatxAttributes::MOUNT_ROOT)
                && x.stx_attributes.contains(StatxAttributes::MOUNT_ROOT)
        }
        Err(_) => false,
    }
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
    /// A socket file: only when the walk's [`Allow`] accepts sockets.
    Socket,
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

/// What a walk accepts beyond the tree rules: only the helper's move of a
/// space asks for more than [`Allow::NONE`] (C117).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Allow {
    /// A regular file with more than one hard link, the walk accepting
    /// it where the caller checks that every name lies in the tree.
    pub hard_links: bool,
    /// A socket file with one name, which is given like any other entry.
    /// A socket in a stopped space's data is never used again; it is not
    /// a way out.
    pub sockets: bool,
    /// With `hard_links`: how many files with more than one name a tree
    /// may hold. The walk keeps 32 bytes for each (device, inode, links,
    /// names seen), so the bound is what bounds its memory.
    pub max_linked_files: usize,
}

/// How many files with more than one name a move takes: [`Allow::MOVE`].
/// A million keep the count of names under about 80 MB, a few times what
/// the walk's other memory is, and far above what an application's data
/// holds (a package cache of hard links lies outside the tree anyway, and
/// is refused for that).
pub const MAX_LINKED_FILES: usize = 1_000_000;

impl Allow {
    /// The tree rules alone.
    pub const NONE: Allow = Allow {
        hard_links: false,
        sockets: false,
        max_linked_files: 0,
    };
    /// A move of a space: hard links whose every name lies inside the
    /// tree, at most [`MAX_LINKED_FILES`] of them, and sockets.
    pub const MOVE: Allow = Allow {
        hard_links: true,
        sockets: true,
        max_linked_files: MAX_LINKED_FILES,
    };
}

struct Walk<'f> {
    allow: Allow,
    /// A count while the tree may change: an entry gone, or swapped,
    /// meanwhile is left out instead of refused.
    counting: bool,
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
    visit_allowing(tree, limits, Allow::NONE, visit)
}

/// As [`visit`], for a count while the tree may still change (a running
/// space's data): an entry that disappears, or is swapped, while it is
/// read is left out instead of refused (C142(6)).
pub(crate) fn visit_counting(
    tree: BorrowedFd<'_>,
    limits: Limits,
    visit: &mut dyn FnMut(&Entry<'_>) -> Result<(), Refusal>,
) -> Result<Summary, Refusal> {
    walk_tree(tree, limits, Allow::NONE, true, visit)
}

/// As [`visit`], accepting what `allow` names beyond the rules.
fn visit_allowing(
    tree: BorrowedFd<'_>,
    limits: Limits,
    allow: Allow,
    visit: &mut dyn FnMut(&Entry<'_>) -> Result<(), Refusal>,
) -> Result<Summary, Refusal> {
    walk_tree(tree, limits, allow, false, visit)
}

fn walk_tree(
    tree: BorrowedFd<'_>,
    limits: Limits,
    allow: Allow,
    counting: bool,
    visit: &mut dyn FnMut(&Entry<'_>) -> Result<(), Refusal>,
) -> Result<Summary, Refusal> {
    let top = rustix::fs::fstat(tree).map_err(|e| {
        Refusal::new("", format!("cannot look at the tree: {e}")).of(RefusalKind::of_errno(e))
    })?;
    if file_type(&top) != FileType::Directory {
        return Err(Refusal::new("", "the tree is not a directory"));
    }
    let mut walk = Walk {
        allow,
        counting,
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
        let mut names = match Dir::read_from(dir) {
            // A directory removed while it is counted.
            Err(Errno::NOENT) if self.counting => return Ok(()),
            other => other,
        }
        .map_err(|e| {
            self.refuse(format!("cannot be read: {e}"))
                .of(RefusalKind::of_errno(e))
        })?;
        while let Some(entry) = names.read() {
            let entry = entry.map_err(|e| {
                self.refuse(format!("cannot be read: {e}"))
                    .of(RefusalKind::of_errno(e))
            })?;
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
            return Err(self
                .refuse(format!(
                    "is one entry more than the {} allowed",
                    self.limits.max_entries
                ))
                .of(RefusalKind::Limit));
        }
        if names::has_control(&name) {
            return Err(self.refuse("has a control character in its name"));
        }
        let stat = match rustix::fs::statat(parent, name.as_slice(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) if self.counting => return Ok(()),
            Err(Errno::NOENT) => return Err(self.refuse("disappeared while the tree was read")),
            Err(e) => {
                return Err(self
                    .refuse(format!("cannot be looked at: {e}"))
                    .of(RefusalKind::of_errno(e)));
            }
        };
        self.summary.entries += 1;
        self.summary.depth = self.summary.depth.max(depth);
        match file_type(&stat) {
            FileType::Directory => {
                if stat.st_dev != self.device || is_mount_root(parent, &name) {
                    return Err(self.refuse("is a mount point"));
                }
                let child =
                    match rustix::fs::openat(parent, name.as_slice(), DIR_FLAGS, Mode::empty()) {
                        Err(Errno::LOOP | Errno::NOTDIR | Errno::NOENT) if self.counting => {
                            return Ok(());
                        }
                        other => other,
                    }
                    .map_err(|e| match e {
                        Errno::LOOP | Errno::NOTDIR | Errno::NOENT => {
                            self.refuse("was swapped for something else while the tree was read")
                        }
                        e => self
                            .refuse(format!("cannot be opened: {e}"))
                            .of(RefusalKind::of_errno(e)),
                    })?;
                let opened = rustix::fs::fstat(&child).map_err(|e| {
                    self.refuse(format!("cannot be looked at: {e}"))
                        .of(RefusalKind::of_errno(e))
                })?;
                if !same_file(&stat, &opened) {
                    if self.counting {
                        return Ok(());
                    }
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
                // A file bind-mounted onto a name of the tree.
                if stat.st_dev != self.device || is_mount_root(parent, &name) {
                    return Err(self.refuse("is a mount point"));
                }
                if stat.st_mode & 0o6000 != 0 {
                    return Err(self.refuse("has a set-user-id or set-group-id bit"));
                }
                if stat.st_nlink != 1 && !self.allow.hard_links {
                    return Err(self.refuse("has more than one hard link"));
                }
                let bytes = self.summary.bytes.saturating_add(size_of(&stat));
                if bytes > self.limits.max_bytes {
                    return Err(self
                        .refuse(format!(
                            "makes the tree larger than the {} bytes allowed",
                            self.limits.max_bytes
                        ))
                        .of(RefusalKind::Limit));
                }
                self.summary.bytes = bytes;
                self.summary.files += 1;
                self.give(Kind::File, parent, &name, &stat, None)
            }
            FileType::Symlink => {
                // A second name of a link (a hard link to it) may lie
                // outside the tree; giving the link an owner would change
                // that one too.
                if stat.st_nlink != 1 {
                    return Err(self.refuse("has more than one hard link"));
                }
                self.summary.links += 1;
                self.give(Kind::Link, parent, &name, &stat, None)
            }
            FileType::Socket if self.allow.sockets => {
                if stat.st_mode & 0o6000 != 0 {
                    return Err(self.refuse("has a set-user-id or set-group-id bit"));
                }
                // As a link: giving it would change a name outside too.
                if stat.st_nlink != 1 {
                    return Err(self.refuse("has more than one hard link"));
                }
                self.give(Kind::Socket, parent, &name, &stat, None)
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

/// A regular file of a tree, as [`list_files`] names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    /// Its names from the top of the tree, joined by `/`; each is text.
    pub path: String,
    /// Its size when the walk saw it.
    pub size: u64,
}

/// Checks the tree by the rules and lists its regular files with their
/// sizes, in the order of the walk. Changes nothing and opens no file but
/// directories. A name that is not text is refused, so that the list can be
/// read back as paths. The list is as long as the number of entries the
/// limits allow at most, so its memory is bounded by them.
pub fn list_files(
    tree: BorrowedFd<'_>,
    limits: Limits,
) -> Result<(Summary, Vec<FileEntry>), Refusal> {
    let mut files = Vec::new();
    let summary = visit(tree, limits, &mut |entry| {
        if entry.kind != Kind::File {
            return Ok(());
        }
        let mut path = String::new();
        for (n, part) in entry.path.iter().enumerate() {
            let Ok(part) = std::str::from_utf8(part) else {
                return Err(entry.refuse("has a name that is not text"));
            };
            if n > 0 {
                path.push('/');
            }
            path.push_str(part);
        }
        files.push(FileEntry {
            path,
            size: size_of(entry.stat),
        });
        Ok(())
    })?;
    Ok((summary, files))
}

/// Opens a regular file of the tree that a walk accepted, for reading,
/// and checks that it is still that file.
pub(crate) fn open_file(entry: &Entry<'_>) -> Result<OwnedFd, Refusal> {
    open_file_allowing(entry, false)
}

/// As [`open_file`], for a count while the tree may change: `None` when
/// the file is gone or was swapped for another meanwhile (C142(6)).
pub(crate) fn open_file_counting(entry: &Entry<'_>) -> Result<Option<OwnedFd>, Refusal> {
    let file = match rustix::fs::openat(entry.parent, entry.name, FILE_FLAGS, Mode::empty()) {
        Ok(file) => file,
        Err(Errno::LOOP | Errno::NOENT | Errno::NXIO) => return Ok(None),
        Err(e) => {
            return Err(entry
                .refuse(format!("cannot be opened: {e}"))
                .of(RefusalKind::of_errno(e)));
        }
    };
    match rustix::fs::fstat(&file) {
        Ok(stat) if file_type(&stat) == FileType::RegularFile && same_file(&stat, entry.stat) => {
            if stat.st_mode & 0o6000 != 0 {
                return Err(entry.refuse("has a set-user-id or set-group-id bit"));
            }
            if stat.st_nlink != 1 {
                return Err(entry.refuse("has more than one hard link"));
            }
            Ok(Some(file))
        }
        Ok(_) => Ok(None),
        Err(e) => Err(entry
            .refuse(format!("cannot be looked at: {e}"))
            .of(RefusalKind::of_errno(e))),
    }
}

/// As [`open_file`]; with `hard_links`, a file with more than one name is
/// opened too, and the caller judges its names.
fn open_file_allowing(entry: &Entry<'_>, hard_links: bool) -> Result<OwnedFd, Refusal> {
    let file = rustix::fs::openat(entry.parent, entry.name, FILE_FLAGS, Mode::empty()).map_err(
        |e| match e {
            Errno::LOOP | Errno::NOENT => {
                entry.refuse("was swapped for something else while the tree was read")
            }
            e => entry
                .refuse(format!("cannot be opened: {e}"))
                .of(RefusalKind::of_errno(e)),
        },
    )?;
    let stat = rustix::fs::fstat(&file).map_err(|e| {
        entry
            .refuse(format!("cannot be looked at: {e}"))
            .of(RefusalKind::of_errno(e))
    })?;
    if file_type(&stat) != FileType::RegularFile || !same_file(&stat, entry.stat) {
        return Err(entry.refuse("was swapped for something else while the tree was read"));
    }
    if stat.st_mode & 0o6000 != 0 {
        return Err(entry.refuse("has a set-user-id or set-group-id bit"));
    }
    if stat.st_nlink != 1 && !hard_links {
        return Err(entry.refuse("has more than one hard link"));
    }
    Ok(file)
}

/// Gives the link `entry` to `uid` and `gid` through a descriptor of the
/// link itself, after checking that it is still the link that was seen.
fn chown_link(entry: &Entry<'_>, uid: Uid, gid: Gid) -> Result<(), Refusal> {
    chown_link_at(entry.parent, entry.name, Some(entry.stat), uid, gid)
        .map_err(|why| entry.refuse(why))
}

/// Gives the link `name` in `parent` to `uid` and `gid` through an
/// `O_PATH | O_NOFOLLOW` descriptor; with `seen`, only if it is still that
/// link. The reason on failure.
pub(crate) fn chown_link_at(
    parent: BorrowedFd<'_>,
    name: &[u8],
    seen: Option<&Stat>,
    uid: Uid,
    gid: Gid,
) -> Result<(), String> {
    let link = rustix::fs::openat(
        parent,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| format!("cannot be opened: {e}"))?;
    let stat = rustix::fs::fstat(&link).map_err(|e| format!("cannot be looked at: {e}"))?;
    if file_type(&stat) != FileType::Symlink || seen.is_some_and(|seen| !same_file(seen, &stat)) {
        return Err("was swapped for something else while the tree was read".to_owned());
    }
    if stat.st_nlink != 1 {
        return Err("has more than one hard link".to_owned());
    }
    rustix::fs::chownat(
        &link,
        "",
        Some(uid),
        Some(gid),
        AtFlags::EMPTY_PATH | AtFlags::SYMLINK_NOFOLLOW,
    )
    .map_err(|e| format!("cannot be given its owner: {e}"))
}

/// The POSIX ACLs, which a finished tree and a tree given away lose.
const ACLS: [&str; 2] = ["system.posix_acl_access", "system.posix_acl_default"];

/// Removes the POSIX ACLs of an open file or directory, and refuses one
/// with an extended attribute of the `user` or `trusted` namespace. The
/// reason on failure.
fn strip_attributes(fd: BorrowedFd<'_>) -> Result<(), String> {
    for acl in ACLS {
        match rustix::fs::fremovexattr(fd, acl) {
            Ok(()) | Err(Errno::NODATA) | Err(Errno::OPNOTSUPP) => {}
            Err(e) => return Err(format!("cannot lose its ACL: {e}")),
        }
    }
    foreign_attributes(fd)
}

/// Refuses an open file or directory with an extended attribute of the
/// `user` or `trusted` namespace or a POSIX ACL: what an archive of a move
/// cannot carry (C142(3)). The reason on failure, naming the attribute.
pub(crate) fn move_attributes(fd: BorrowedFd<'_>) -> Result<(), String> {
    let mut list = vec![0u8; 64 * 1024];
    let length = match rustix::fs::flistxattr(fd, &mut list[..]) {
        Ok(length) => length,
        Err(Errno::OPNOTSUPP) => 0,
        Err(e) => return Err(format!("cannot list its extended attributes: {e}")),
    };
    for name in list.get(..length).unwrap_or(&[]).split(|b| *b == 0) {
        if name.starts_with(b"user.") || name.starts_with(b"trusted.") {
            return Err(format!(
                "has the extended attribute `{}`, which a move does not carry",
                names::show(name)
            ));
        }
        if ACLS.iter().any(|acl| acl.as_bytes() == name) {
            return Err(format!(
                "has a POSIX ACL (`{}`), which a move does not carry",
                names::show(name)
            ));
        }
    }
    Ok(())
}

/// Refuses an open file or directory with an extended attribute of the
/// `user` or `trusted` namespace. The reason on failure.
fn foreign_attributes(fd: BorrowedFd<'_>) -> Result<(), String> {
    let mut list = vec![0u8; 64 * 1024];
    let listed = rustix::fs::flistxattr(fd, &mut list[..]);
    foreign_in(&list, listed)
}

/// As [`foreign_attributes`], for a file reached by a path (a descriptor's
/// name under `/proc`, the file being open only by `O_PATH`).
fn foreign_attributes_at(path: &str) -> Result<(), String> {
    let mut list = vec![0u8; 64 * 1024];
    let listed = rustix::fs::listxattr(path, &mut list[..]);
    foreign_in(&list, listed)
}

fn foreign_in(list: &[u8], listed: rustix::io::Result<usize>) -> Result<(), String> {
    let length = match listed {
        Ok(length) => length,
        Err(Errno::OPNOTSUPP) => 0,
        Err(e) => return Err(format!("cannot list its extended attributes: {e}")),
    };
    for name in list.get(..length).unwrap_or(&[]).split(|b| *b == 0) {
        if name.starts_with(b"user.") || name.starts_with(b"trusted.") {
            return Err(format!(
                "has the extended attribute `{}`",
                names::show(name)
            ));
        }
    }
    Ok(())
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
    let give = |fd: BorrowedFd<'_>, mode: u32| -> Result<(), String> {
        strip_attributes(fd)?;
        rustix::fs::fchown(fd, Some(uid), Some(gid))
            .and_then(|()| rustix::fs::fchmod(fd, Mode::from_bits_truncate(mode)))
            .map_err(|e| format!("cannot be changed: {e}"))
    };
    visit(tree, UNLIMITED, &mut |entry| match entry.kind {
        Kind::Enter => Ok(()),
        Kind::Leave => {
            let Some(dir) = entry.dir else {
                return Err(entry.refuse("was not opened"));
            };
            give(dir, 0o555).map_err(|why| entry.refuse(why))
        }
        Kind::File => {
            let file = open_file(entry)?;
            give(file.as_fd(), read_only_mode(Kind::File, entry.stat.st_mode))
                .map_err(|why| entry.refuse(why))
        }
        Kind::Link => chown_link(entry, uid, gid),
        Kind::Socket => Err(entry.refuse("is a socket, a pipe or a device")),
    })
    .map_err(io::Error::other)?;
    give(tree, 0o555).map_err(|why| io::Error::other(format!("the tree's top {why}")))
}

/// Gives every entry of the tree, the top included, to `uid` and `gid`,
/// setting no mode (removing an ACL leaves the group's bits as the ACL's
/// mask had them). Links themselves change owner; what they point to
/// is not looked at. POSIX ACLs are removed, and an entry with an extended
/// attribute of the `user` or `trusted` namespace is refused. Refuses a
/// tree that breaks the rules.
pub fn give_to(tree: BorrowedFd<'_>, uid: u32, gid: u32) -> io::Result<()> {
    let (uid, gid) = (Uid::from_raw(uid), Gid::from_raw(gid));
    let give = |fd: BorrowedFd<'_>| -> Result<(), String> {
        strip_attributes(fd)?;
        rustix::fs::fchown(fd, Some(uid), Some(gid)).map_err(|e| format!("cannot be given: {e}"))
    };
    visit(tree, UNLIMITED, &mut |entry| match entry.kind {
        Kind::Enter => Ok(()),
        Kind::Leave => match entry.dir {
            Some(dir) => give(dir).map_err(|why| entry.refuse(why)),
            None => Err(entry.refuse("was not opened")),
        },
        Kind::File => {
            let file = open_file(entry)?;
            give(file.as_fd()).map_err(|why| entry.refuse(why))
        }
        Kind::Link => chown_link(entry, uid, gid),
        Kind::Socket => Err(entry.refuse("is a socket, a pipe or a device")),
    })
    .map_err(io::Error::other)?;
    give(tree).map_err(|why| io::Error::other(format!("the tree's top {why}")))
}

/// A user and its group, as an entry of a tree is owned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ids {
    pub uid: u32,
    pub gid: u32,
}

impl Ids {
    fn owns(self, stat: &Stat) -> bool {
        stat.st_uid == self.uid && stat.st_gid == self.gid
    }
}

/// What [`give_between`] does to an entry, from what `fstat` says of the
/// descriptor that is then changed: `Ok(true)` to give it, `Ok(false)` to
/// accept it as it is, or the reason it stops the walk.
fn judge(stat: &Stat, from: Option<Ids>, to: Ids) -> Result<bool, String> {
    if file_type(stat) != FileType::Symlink && stat.st_mode & 0o6000 != 0 {
        return Err("has a set-user-id or set-group-id bit".to_owned());
    }
    if to.owns(stat) {
        return Ok(false);
    }
    if from.is_some_and(|from| from.owns(stat)) {
        return Ok(true);
    }
    Err(format!(
        "belongs to user {} and group {}, which is neither the giver nor the receiver",
        stat.st_uid, stat.st_gid
    ))
}

/// Why [`give_between`] did not finish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GiveError {
    /// The tree breaks a rule, and the walk stopped at that entry.
    Refused(Refusal),
    /// The caller asked the walk to stop (its `stop` said so) before the
    /// next entry: what was given stays given, and the same walk repeated
    /// finishes it.
    Stopped,
}

impl std::fmt::Display for GiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GiveError::Refused(refusal) => refusal.fmt(f),
            GiveError::Stopped => f.write_str("the walk was stopped before its end"),
        }
    }
}

impl std::error::Error for GiveError {}

/// The names of the files with more than one hard link, as a walk counts
/// them: for each (device, inode), how many links the file has and how
/// many of its names the tree holds. No path is kept: the refusal names
/// the entry from a second walk ([`Names::first_outside`]).
struct Names {
    files: std::collections::HashMap<(u64, u64), (u64, u64)>,
    bound: usize,
}

/// How many names a file has. The kernel's count is narrower on some
/// architectures than on others.
#[allow(clippy::useless_conversion)]
fn links_of(stat: &Stat) -> u64 {
    u64::from(stat.st_nlink)
}

impl Names {
    fn new(bound: usize) -> Self {
        Names {
            files: std::collections::HashMap::new(),
            bound,
        }
    }

    fn count(&mut self, entry: &Entry<'_>) -> Result<(), Refusal> {
        let stat = entry.stat;
        let key = (stat.st_dev, stat.st_ino);
        let links = links_of(stat);
        if !self.files.contains_key(&key) && self.files.len() >= self.bound {
            return Err(entry.refuse(format!(
                "is one file with several hard links more than the {} a move takes; replace \
                 hard links in the space's data with copies, or remove them",
                self.bound
            )));
        }
        let names = self.files.entry(key).or_insert((links, 0));
        if names.0 != links {
            return Err(entry.refuse("was given another name while the tree was read"));
        }
        names.1 += 1;
        Ok(())
    }

    /// Whether the tree holds every name of every file counted.
    fn all_inside(&self) -> bool {
        self.files.values().all(|(links, seen)| seen == links)
    }

    /// Whether the file `stat` says, with one name or counted with all
    /// of its names, still has exactly the names the tree was seen to
    /// hold.
    fn still_inside(&self, stat: &Stat) -> bool {
        let now = links_of(stat);
        now == 1
            || self
                .files
                .get(&(stat.st_dev, stat.st_ino))
                .is_some_and(|(links, seen)| *links == now && seen == links)
    }

    /// The refusal of the first file of the tree with a name outside it,
    /// found by a walk that changes nothing.
    fn first_outside(&self, tree: BorrowedFd<'_>, allow: Allow) -> Refusal {
        let found = visit_allowing(tree, UNLIMITED, allow, &mut |entry| match entry.kind {
            Kind::File if !self.still_inside(entry.stat) => {
                Err(entry.refuse("has a hard link whose name lies outside the tree"))
            }
            _ => Ok(()),
        });
        match found {
            Err(refusal) => refusal,
            Ok(_) => Refusal::new(
                "",
                "a file with several hard links has a name outside the tree, or the tree \
                 changed while it was read",
            ),
        }
    }
}

/// The reason a walk stopped on its caller's word, kept apart from every
/// reason a tree is refused for.
const STOPPED: &str = "\u{0}stopped";

/// Gives every entry beneath the top of the tree that belongs to `from`
/// (user and group) to `to`, and accepts one that is `to`'s already: a
/// walk that was interrupted is repeated to its end. The top itself is
/// not changed: [`give_one`] does that, before or after, as the caller
/// needs.
///
/// No mode is asked for, but the kernel changes some as an owner changes:
/// `fchown` clears the set-user-id and set-group-id bits (which the walk
/// refuses anyway) and removes a file's capabilities
/// (`security.capability`), and removing a POSIX ACL leaves the group's
/// permission bits as the ACL's mask had them.
///
/// The tree rules hold ([`check`]): a socket, pipe or device, a file with
/// a set-user-id or set-group-id bit, a file with more than one hard link,
/// a mount point or a name with a control character stops the walk, as
/// does a directory with a set-user-id or set-group-id bit and an entry
/// that belongs to anyone but `from` or `to`. What `allow` names is
/// accepted beyond them ([`Allow::MOVE`] for a move of a space, C117): a
/// file with more than one hard link when every one of its names lies in
/// the tree (the names are counted against the link count in a first
/// pass, and the count is checked again on the open file before it is
/// given; at most `allow.max_linked_files` such files), and a socket with
/// one name, given through a descriptor of the socket itself.
/// A symbolic link is given as a link, through a descriptor of the link
/// itself; what it points to is never looked at. POSIX ACLs are removed
/// from what is given, and an entry with an extended attribute of the
/// `user` or `trusted` namespace stops the walk.
///
/// Every check of an entry that is changed is made with `fstat` on the
/// open descriptor that is then changed, and that descriptor is the entry
/// that the walk saw (device and inode): a name swapped meanwhile cannot
/// redirect a change. With `change` false the walk changes nothing and
/// only checks, extended attributes included (it opens each regular file
/// to read them); a refusal then leaves the tree as it was.
/// A refusal of a walk that changes can leave it partly given.
///
/// `stop` is asked before each entry; when it says true, the walk ends
/// there with [`GiveError::Stopped`].
pub fn give_between(
    tree: BorrowedFd<'_>,
    from: Option<Ids>,
    to: Ids,
    change: bool,
    allow: Allow,
    stop: &dyn Fn() -> bool,
) -> Result<Summary, GiveError> {
    let refused = |refusal: Refusal| {
        if refusal.reason == STOPPED {
            GiveError::Stopped
        } else {
            GiveError::Refused(refusal)
        }
    };
    let halt = |entry: &Entry<'_>| -> Result<(), Refusal> {
        if stop() {
            Err(entry.refuse(STOPPED))
        } else {
            Ok(())
        }
    };
    let mut names = Names::new(allow.max_linked_files);
    if allow.hard_links {
        visit_allowing(tree, UNLIMITED, allow, &mut |entry| {
            halt(entry)?;
            match entry.kind {
                Kind::File if entry.stat.st_nlink != 1 => names.count(entry),
                _ => Ok(()),
            }
        })
        .map_err(refused)?;
        if !names.all_inside() {
            return Err(GiveError::Refused(names.first_outside(tree, allow)));
        }
    }
    let names = &names;
    let open = |entry: &Entry<'_>| -> Result<OwnedFd, Refusal> {
        let file = open_file_allowing(entry, allow.hard_links)?;
        let stat = rustix::fs::fstat(&file).map_err(|e| {
            entry
                .refuse(format!("cannot be looked at: {e}"))
                .of(RefusalKind::of_errno(e))
        })?;
        if !names.still_inside(&stat) {
            return Err(entry.refuse("has a hard link whose name lies outside the tree"));
        }
        Ok(file)
    };
    let (uid, gid) = (Uid::from_raw(to.uid), Gid::from_raw(to.gid));
    let give = |fd: BorrowedFd<'_>| -> Result<(), String> {
        let stat = rustix::fs::fstat(fd).map_err(|e| format!("cannot be looked at: {e}"))?;
        if !judge(&stat, from, to)? {
            return Ok(());
        }
        strip_attributes(fd)?;
        rustix::fs::fchown(fd, Some(uid), Some(gid)).map_err(|e| format!("cannot be given: {e}"))
    };
    if !change {
        foreign_attributes(tree)
            .map_err(|why| GiveError::Refused(Refusal::new("", format!("the tree's top {why}"))))?;
    }
    visit_allowing(tree, UNLIMITED, allow, &mut |entry| {
        halt(entry)?;
        // What `statat` saw decides early, and changes nothing.
        judge(entry.stat, from, to).map_err(|why| entry.refuse(why))?;
        if !change {
            // The attributes that would stop the walk later, looked at
            // through the entry's own descriptor.
            let checked = match entry.kind {
                Kind::Leave => match entry.dir {
                    Some(dir) => foreign_attributes(dir),
                    None => return Err(entry.refuse("was not opened")),
                },
                Kind::File => foreign_attributes(open(entry)?.as_fd()),
                Kind::Socket => {
                    let socket = open_socket(entry)?;
                    foreign_attributes_at(&fd_path(socket.as_fd()))
                }
                Kind::Enter | Kind::Link => Ok(()),
            };
            return checked.map_err(|why| entry.refuse(why));
        }
        match entry.kind {
            Kind::Enter => Ok(()),
            Kind::Leave => match entry.dir {
                Some(dir) => give(dir).map_err(|why| entry.refuse(why)),
                None => Err(entry.refuse("was not opened")),
            },
            Kind::File => {
                let file = open(entry)?;
                give(file.as_fd()).map_err(|why| entry.refuse(why))
            }
            Kind::Link => give_link(entry, from, to),
            Kind::Socket => give_socket(entry, from, to),
        }
    })
    .map_err(refused)
}

/// The name under `/proc` of an open descriptor, through which an
/// attribute of a file that is open only by `O_PATH` is reached.
fn fd_path(fd: BorrowedFd<'_>) -> String {
    use std::os::fd::AsRawFd;
    format!("/proc/self/fd/{}", fd.as_raw_fd())
}

/// Opens the socket of `entry` with `O_PATH | O_NOFOLLOW` (a socket is
/// never opened for use) and checks that it is the socket the walk saw.
fn open_socket(entry: &Entry<'_>) -> Result<OwnedFd, Refusal> {
    let socket = rustix::fs::openat(
        entry.parent,
        entry.name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| {
        entry
            .refuse(format!("cannot be opened: {e}"))
            .of(RefusalKind::of_errno(e))
    })?;
    let stat = rustix::fs::fstat(&socket).map_err(|e| {
        entry
            .refuse(format!("cannot be looked at: {e}"))
            .of(RefusalKind::of_errno(e))
    })?;
    if file_type(&stat) != FileType::Socket || !same_file(entry.stat, &stat) {
        return Err(entry.refuse("was swapped for something else while the tree was read"));
    }
    Ok(socket)
}

/// Gives the socket of `entry` through a descriptor of the socket itself,
/// as [`give_link`] gives a link.
fn give_socket(entry: &Entry<'_>, from: Option<Ids>, to: Ids) -> Result<(), Refusal> {
    let socket = open_socket(entry)?;
    let stat = rustix::fs::fstat(&socket).map_err(|e| {
        entry
            .refuse(format!("cannot be looked at: {e}"))
            .of(RefusalKind::of_errno(e))
    })?;
    if stat.st_nlink != 1 {
        return Err(entry.refuse("has more than one hard link"));
    }
    if !judge(&stat, from, to).map_err(|why| entry.refuse(why))? {
        return Ok(());
    }
    let path = fd_path(socket.as_fd());
    for acl in ACLS {
        match rustix::fs::removexattr(path.as_str(), acl) {
            Ok(()) | Err(Errno::NODATA) | Err(Errno::OPNOTSUPP) => {}
            Err(e) => {
                return Err(entry
                    .refuse(format!("cannot lose its ACL: {e}"))
                    .of(RefusalKind::of_errno(e)));
            }
        }
    }
    foreign_attributes_at(&path).map_err(|why| entry.refuse(why))?;
    rustix::fs::chownat(
        &socket,
        "",
        Some(Uid::from_raw(to.uid)),
        Some(Gid::from_raw(to.gid)),
        AtFlags::EMPTY_PATH,
    )
    .map_err(|e| {
        entry
            .refuse(format!("cannot be given its owner: {e}"))
            .of(RefusalKind::of_errno(e))
    })
}

/// Gives the link of `entry` through an `O_PATH | O_NOFOLLOW` descriptor
/// of the link itself, checked with `fstat` to be the link that was seen
/// and to belong to `from`.
fn give_link(entry: &Entry<'_>, from: Option<Ids>, to: Ids) -> Result<(), Refusal> {
    let link = rustix::fs::openat(
        entry.parent,
        entry.name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| {
        entry
            .refuse(format!("cannot be opened: {e}"))
            .of(RefusalKind::of_errno(e))
    })?;
    let stat = rustix::fs::fstat(&link).map_err(|e| {
        entry
            .refuse(format!("cannot be looked at: {e}"))
            .of(RefusalKind::of_errno(e))
    })?;
    if file_type(&stat) != FileType::Symlink || !same_file(entry.stat, &stat) {
        return Err(entry.refuse("was swapped for something else while the tree was read"));
    }
    // A second name made since the walk saw the link may lie outside.
    if stat.st_nlink != 1 {
        return Err(entry.refuse("has more than one hard link"));
    }
    if !judge(&stat, from, to).map_err(|why| entry.refuse(why))? {
        return Ok(());
    }
    rustix::fs::chownat(
        &link,
        "",
        Some(Uid::from_raw(to.uid)),
        Some(Gid::from_raw(to.gid)),
        AtFlags::EMPTY_PATH | AtFlags::SYMLINK_NOFOLLOW,
    )
    .map_err(|e| {
        entry
            .refuse(format!("cannot be given its owner: {e}"))
            .of(RefusalKind::of_errno(e))
    })
}

/// Gives the open directory `fd` to `to` if it belongs to `from`,
/// accepts it if it is `to`'s already, and refuses it otherwise, as
/// [`give_between`] does for each entry: the top of a tree.
pub fn give_one(fd: BorrowedFd<'_>, from: Option<Ids>, to: Ids) -> io::Result<()> {
    let stat = rustix::fs::fstat(fd)?;
    if file_type(&stat) != FileType::Directory {
        return Err(io::Error::other("the tree's top is not a directory"));
    }
    let wanted =
        judge(&stat, from, to).map_err(|why| io::Error::other(format!("the tree's top {why}")))?;
    if !wanted {
        return Ok(());
    }
    strip_attributes(fd).map_err(|why| io::Error::other(format!("the tree's top {why}")))?;
    rustix::fs::fchown(fd, Some(Uid::from_raw(to.uid)), Some(Gid::from_raw(to.gid)))
        .map_err(io::Error::from)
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

/// How far a removal may go before it gives up, counted for that removal
/// alone (C122(6)): at most `passes` passes over **each** directory's
/// names (one pass reads at most 4096 names), at most `dirs` directories
/// entered, and not after `deadline`. A removal that gives up fails with
/// [`io::ErrorKind::TimedOut`] and leaves what it did not remove.
///
/// The passes are per directory, so a large tree of many small
/// directories is removed within its count of directories, while one
/// directory that something keeps filling is given up on after its own
/// passes. The Hub's own removals in a directory the runtime user can
/// write to are bounded (C120(3)): a writer that keeps adding names would
/// otherwise keep the removal going for ever. Inside a maintenance
/// container the container's own time limit bounds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bound {
    /// Passes over one directory.
    pub passes: u64,
    /// Directories the removal may still enter.
    pub dirs: u64,
    pub deadline: Option<std::time::Instant>,
}

impl Bound {
    /// No bound but the one against a tree that stops getting smaller.
    pub const NONE: Bound = Bound {
        passes: u64::MAX,
        dirs: u64::MAX,
        deadline: None,
    };

    /// At most `passes` passes over each directory, `dirs` directories,
    /// and `time` from now.
    pub fn within(passes: u64, dirs: u64, time: std::time::Duration) -> Bound {
        Bound {
            passes,
            dirs,
            deadline: std::time::Instant::now().checked_add(time),
        }
    }

    fn given_up(what: &str) -> io::Error {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "the removal was given up at its bound ({what}): the tree is too large, or \
                 something keeps adding to it"
            ),
        )
    }

    /// Enters one more directory, or says why it may not.
    fn enter(&mut self) -> io::Result<()> {
        if self.dirs == 0 {
            return Err(Bound::given_up("directories"));
        }
        self.dirs -= 1;
        Ok(())
    }

    /// Takes one pass over a directory that has had `done` passes, or says
    /// why there is none left.
    fn take(&self, done: u64) -> io::Result<()> {
        if done >= self.passes {
            return Err(Bound::given_up("passes over one directory"));
        }
        if self
            .deadline
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            return Err(Bound::given_up("time"));
        }
        Ok(())
    }
}

/// Removes `name` inside `parent` and everything beneath it; a name that
/// is not there is not an error. Only names are removed: no link is
/// followed, no file is opened, nothing outside the tree is changed. A
/// mount point, `name` itself or one inside it, is refused.
pub fn remove(parent: BorrowedFd<'_>, name: &OsStr) -> io::Result<()> {
    remove_within(parent, name, Bound::NONE)
}

/// [`remove`], giving up at `bound`.
pub fn remove_within(parent: BorrowedFd<'_>, name: &OsStr, bound: Bound) -> io::Result<()> {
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
    // A mount point is refused, as inside the tree: what is mounted there
    // is not the tree's to empty.
    if device != rustix::fs::fstat(parent)?.st_dev
        || stat.st_dev != device
        || is_mount_root(parent, bytes)
    {
        return Err(io::Error::other(format!(
            "`{}` is a mount point and is not removed",
            names::show(bytes)
        )));
    }
    let mut moves = Moves::default();
    let mut bound = bound;
    // Emptied, then removed; what was added meanwhile is emptied again,
    // within the same bound (C122(6)).
    loop {
        empty(top.as_fd(), top.as_fd(), device, 0, &mut moves, &mut bound)?;
        match rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR) {
            Ok(()) | Err(Errno::NOENT) => return Ok(()),
            Err(Errno::NOTEMPTY | Errno::EXIST) => continue,
            Err(e) => return Err(failed("remove the directory", bytes, e)),
        }
    }
}

/// Removes everything inside the directory `dir`, and leaves `dir`.
pub fn empty_dir(dir: BorrowedFd<'_>) -> io::Result<()> {
    empty_dir_within(dir, Bound::NONE)
}

/// [`empty_dir`], giving up at `bound`.
pub fn empty_dir_within(dir: BorrowedFd<'_>, bound: Bound) -> io::Result<()> {
    let device = rustix::fs::fstat(dir)?.st_dev;
    let mut bound = bound;
    empty(dir, dir, device, 0, &mut Moves::default(), &mut bound)
}

/// How many names of a directory a removal holds at once. It holds as many
/// for each directory above it, of which there are [`MAX_REMOVE_DEPTH`] at
/// most.
const BATCH: usize = 4096;

/// The next names of `listing`, at most [`BATCH`]; none at its end.
fn batch(listing: &mut Dir) -> io::Result<Vec<OsString>> {
    let mut out = Vec::new();
    for entry in listing {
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

/// What a removal keeps of the directories it moves to the top.
#[derive(Default)]
struct Moves {
    /// How many names were removed or moved, in the whole tree.
    done: u64,
    /// Why the last one that could not be moved was not, in this pass over
    /// the whole tree: a quota that is used up, for example. The rest is
    /// removed first, which may be what makes room.
    refused: Option<io::Error>,
}

/// The algorithm of the helper's `files::remove_tree`, which this
/// follows: passes over the directory until it is empty, a directory
/// deeper than `MAX_REMOVE_DEPTH` moved to the top first.
fn empty(
    dir: BorrowedFd<'_>,
    top: BorrowedFd<'_>,
    device: u64,
    depth: usize,
    moves: &mut Moves,
    bound: &mut Bound,
) -> io::Result<()> {
    // Passes in a row that removed nothing: a tree that something keeps
    // filling is given up on.
    let mut stalled = 0;
    let mut passes = 0u64;
    bound.enter()?;
    let mut listing = Dir::read_from(dir)?;
    // Of this pass: whether there was anything, whether something of it is
    // gone, and what was done before it.
    let (mut found, mut progress, mut before) = (false, false, moves.done);
    loop {
        bound.take(passes)?;
        let names = batch(&mut listing)?;
        if names.is_empty() {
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
                    return Err(Bound::given_up(
                        "passes that removed nothing: the tree does not get empty",
                    ));
                }
            }
            if depth == 0 {
                moves.refused = None;
            }
            listing = Dir::read_from(dir)?;
            (found, progress, before) = (false, false, moves.done);
            continue;
        }
        found = true;
        passes += 1;
        for name in &names {
            let bytes = names::os(name);
            let stat = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(Errno::NOENT) => continue,
                Err(e) => return Err(failed("look at", bytes, e)),
            };
            if file_type(&stat) != FileType::Directory {
                match rustix::fs::unlinkat(dir, name, AtFlags::empty()) {
                    Ok(()) => (progress, moves.done) = (true, moves.done + 1),
                    // Gone, or swapped for a directory: the next pass.
                    Err(Errno::NOENT | Errno::ISDIR) => {}
                    Err(e) => return Err(failed("remove", bytes, e)),
                }
                continue;
            }
            match rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR) {
                Ok(()) => {
                    progress = true;
                    moves.done += 1;
                    continue;
                }
                Err(Errno::NOENT | Errno::NOTDIR) => continue,
                Err(Errno::NOTEMPTY | Errno::EXIST) => {}
                Err(e) => return Err(failed("remove the directory", bytes, e)),
            }
            if stat.st_dev != device || is_mount_root(dir, bytes) {
                return Err(io::Error::other(format!(
                    "`{}` is a mount point inside the tree",
                    names::show(bytes)
                )));
            }
            if depth >= MAX_REMOVE_DEPTH {
                match move_to_top(dir, name, top) {
                    Ok(()) => (progress, moves.done) = (true, moves.done + 1),
                    // The other names first.
                    Err(e) => moves.refused = Some(e),
                }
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
            empty(child.as_fd(), top, device, depth + 1, moves, bound)?;
            match rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR) {
                Ok(()) => (progress, moves.done) = (true, moves.done + 1),
                Err(Errno::NOENT | Errno::NOTDIR | Errno::NOTEMPTY | Errno::EXIST) => {}
                Err(e) => return Err(failed("remove the directory", bytes, e)),
            }
        }
    }
}

/// Moves the directory `name` of `dir` to the top. A program that wrote the
/// tree may have made any name there before, so the new one is not to be
/// known.
fn move_to_top(dir: BorrowedFd<'_>, name: &OsStr, top: BorrowedFd<'_>) -> io::Result<()> {
    for _ in 0..16 {
        match rustix::fs::renameat(dir, name, top, removing_name().as_str()) {
            Ok(()) | Err(Errno::NOENT) => return Ok(()),
            // The new name is taken: another.
            Err(Errno::NOTEMPTY | Errno::EXIST | Errno::NOTDIR | Errno::ISDIR) => {}
            Err(e) => return Err(failed("move the directory", names::os(name), e)),
        }
    }
    Err(io::Error::other(format!(
        "`{}` cannot be moved up to be removed",
        names::show(names::os(name))
    )))
}

/// A name that nobody can know before, for what a removal moves to the top
/// of its tree. The keys of a [`RandomState`](std::hash::RandomState) come
/// from the kernel's random numbers.
pub fn removing_name() -> String {
    use std::hash::BuildHasher;
    let number = std::hash::RandomState::new().hash_one(0);
    format!(".openseat-removing-{number:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// However many names a directory has, so many are held at once, and the
    /// next ones follow. Mutations caught: no bound; each read from the start.
    #[test]
    fn a_removal_holds_a_bounded_number_of_names() {
        let root = tempfile::tempdir().unwrap();
        for n in 0..2 * BATCH + 10 {
            std::fs::write(root.path().join(n.to_string()), "").unwrap();
        }
        let dir = std::fs::File::open(root.path()).unwrap();
        let mut listing = Dir::read_from(&dir).unwrap();
        let mut seen = std::collections::HashSet::new();
        for expected in [BATCH, BATCH, 10, 0] {
            let names = batch(&mut listing).unwrap();
            assert_eq!(names.len(), expected);
            seen.extend(names);
        }
        assert_eq!(seen.len(), 2 * BATCH + 10);
    }
}
