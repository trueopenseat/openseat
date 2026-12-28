//! Opening what lies in a tree that somebody else wrote, one name at a
//! time (the hand-over of a run's output, the output served to viewers, a
//! sandbox's C library).
//!
//! The kernel has a call for this, `openat2` with its resolve flags, and
//! nothing here uses it: systemd answers it with ENOSYS in every unit with
//! `RestrictSUIDSGID=yes`, which the Hub's own units have. What is here
//! works the same in a unit, in a container and in a shell, so that the
//! way the tests take is the way an installed Hub takes.
//!
//! An entry is first **held** ([`hold`]): opened with `O_PATH |
//! O_NOFOLLOW` by its single name in a directory that is already open.
//! That gives a descriptor of the entry itself, whatever it is. It opens
//! no device, waits for no writer of a pipe and follows no link. The
//! entry is then looked at through that descriptor and refused when it is
//! a link, or lies on another mount than its directory: the mount's id is
//! compared (`STATX_MNT_ID`), which also tells a bind mount from the same
//! file system. Only a regular file or a directory is then **opened**
//! ([`Held::open`]), through `/proc/self/fd/<n>` of the held descriptor.
//!
//! The owner of the tree may change it at any moment:
//!
//! *   A name swapped before it is held: what is held is what is judged.
//! *   A name swapped after it is held: nothing asks for the name again.
//!     The kernel resolves `/proc/self/fd/<n>` to the very file the
//!     descriptor is of, so what was judged is what is opened. A file does
//!     not change its type, and a held descriptor keeps its mount, so the
//!     two answers stay true, and the mount's id is not given to another.
//! *   A file whose rights changed after it was held: the opening through
//!     `/proc` checks the file's rights as they are then, as an opening by
//!     name does. `O_PATH` gives no right to read.
//! *   A file whose owner, links or size changed: the caller looks at the
//!     open file.
//!
//! [`open_in_root`] resolves a path as a process with that root would,
//! links included. It follows them itself, name by name, and never asks
//! the kernel for `..`, so it cannot be led out of the root.

use rustix::fs::{AtFlags, FileType, Mode, OFlags, Statx, StatxFlags};
use rustix::io::Errno;
use std::ffi::OsStr;
use std::fmt;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// The most links followed for one path, as the kernel's own limit.
pub const MAX_LINKS: usize = 40;

/// The deepest directory below a root that a path may lead through. Each
/// is held open while the path is resolved.
pub const MAX_ROOT_DEPTH: usize = 128;

/// Why an entry was not opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenError {
    /// There is no entry of that name, or the name is not one.
    Absent,
    /// It is a link; or, below a root, links without an end.
    Link,
    /// It is a mount point.
    MountPoint,
    /// It is something else than was asked for.
    Kind(FileType),
    /// The system said no. This is never "not found".
    System { what: &'static str, errno: Errno },
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpenError::Absent => f.write_str("it is not there"),
            OpenError::Link => f.write_str("it is a link"),
            OpenError::MountPoint => f.write_str("it is a mount point"),
            OpenError::Kind(FileType::Directory) => f.write_str("it is a directory"),
            OpenError::Kind(FileType::RegularFile) => f.write_str("it is a regular file"),
            OpenError::Kind(_) => f.write_str("it is a pipe, a socket or a device"),
            OpenError::System { what, errno } => write!(f, "cannot {what}: {errno}"),
        }
    }
}

impl std::error::Error for OpenError {}

fn system(what: &'static str) -> impl Fn(Errno) -> OpenError {
    move |errno| OpenError::System { what, errno }
}

/// An entry of a tree, held by a descriptor that cannot read it.
#[derive(Debug)]
pub struct Held {
    fd: OwnedFd,
    kind: FileType,
    mount: u64,
}

impl AsFd for Held {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// The type of an open entry and the id of its mount.
fn look(fd: BorrowedFd<'_>) -> Result<(FileType, u64), OpenError> {
    let mask = StatxFlags::TYPE | StatxFlags::MNT_ID;
    let seen = rustix::fs::statx(fd, c"", AtFlags::EMPTY_PATH, mask)
        .map_err(system("look at an entry"))?;
    said(&seen)
}

/// What a look said, if it said both: a kernel that does not name the
/// mount (before Linux 5.8) is not taken to say that it is the same.
fn said(seen: &Statx) -> Result<(FileType, u64), OpenError> {
    if !StatxFlags::from_bits_retain(seen.stx_mask).contains(StatxFlags::TYPE | StatxFlags::MNT_ID)
    {
        return Err(OpenError::System {
            what: "tell the mount of an entry (Linux 5.8 or later is needed)",
            errno: Errno::NOSYS,
        });
    }
    let kind = FileType::from_raw_mode(seen.stx_mode.into());
    Ok((kind, seen.stx_mnt_id))
}

/// Whether `name` is one plain name: not empty, not `.` or `..`, and
/// without a separator.
fn is_plain(name: &OsStr) -> bool {
    let name = name.as_bytes();
    !matches!(name, b"" | b"." | b"..") && !name.contains(&b'/') && !name.contains(&0)
}

/// Holds the entry `name` of `dir`, whatever it is.
fn hold_any(dir: BorrowedFd<'_>, name: &OsStr) -> Result<Held, OpenError> {
    if !is_plain(name) {
        return Err(OpenError::Absent);
    }
    let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::openat(dir, name, flags, Mode::empty()).map_err(|e| match e {
        Errno::NOENT | Errno::NOTDIR | Errno::NAMETOOLONG => OpenError::Absent,
        e => system("open an entry")(e),
    })?;
    let (kind, mount) = look(fd.as_fd())?;
    Ok(Held { fd, kind, mount })
}

/// Holds the entry `name` of `dir`: any kind of entry but a link, on the
/// mount of `dir`. `name` is one plain name.
pub fn hold(dir: impl AsFd, name: &OsStr) -> Result<Held, OpenError> {
    let dir = dir.as_fd();
    let held = hold_any(dir, name)?;
    if held.kind == FileType::Symlink {
        return Err(OpenError::Link);
    }
    if held.mount != look(dir)?.1 {
        return Err(OpenError::MountPoint);
    }
    Ok(held)
}

/// Opens the directory `name` of `dir` for reading, as [`hold`] says.
pub fn open_dir(dir: impl AsFd, name: &OsStr) -> Result<OwnedFd, OpenError> {
    hold(dir, name)?.open(FileType::Directory)
}

/// Opens the regular file `name` of `dir` for reading, as [`hold`] says.
pub fn open_file(dir: impl AsFd, name: &OsStr) -> Result<OwnedFd, OpenError> {
    hold(dir, name)?.open(FileType::RegularFile)
}

impl Held {
    pub fn kind(&self) -> FileType {
        self.kind
    }

    /// Opens the held entry itself for reading, if it is what is `wanted`:
    /// a regular file or a directory. Nothing else is ever opened: a
    /// device can act on being opened, and a pipe has two ends.
    ///
    /// The opening does not wait, also not for the owner of the file to
    /// give up a lease of it: that is [`Errno::AGAIN`].
    pub fn open(&self, wanted: FileType) -> Result<OwnedFd, OpenError> {
        if self.kind != wanted || !matches!(wanted, FileType::RegularFile | FileType::Directory) {
            return Err(OpenError::Kind(self.kind));
        }
        // No `O_NOFOLLOW`: the entry of `/proc` is itself a link of the
        // kernel's, to the file and not to a name.
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
        let through = format!("/proc/self/fd/{}", self.fd.as_raw_fd());
        rustix::fs::open(through, flags, Mode::empty()).map_err(system(
            "open an entry through /proc/self/fd (`/proc` must be mounted)",
        ))
    }
}

/// Opens for reading the regular file that `path` names to a process
/// whose root directory is `root`. Links are followed as that process
/// would follow them: an absolute one from `root`, and `..` in `root`
/// stays there. Mounts below `root` are entered, since the process would
/// see them. No link in a `/proc` is followed: some lead to an open file
/// or to the root of a process, whatever their text says.
pub fn open_in_root(root: impl AsFd, path: &Path) -> Result<OwnedFd, OpenError> {
    let root = root.as_fd();
    // The directories from the root to where the path has led, so that
    // `..` is the one before and is never asked of the kernel.
    let mut at: Vec<Held> = Vec::new();
    // The names still to come, the next one last.
    let mut names = Vec::new();
    push_names(&mut names, path.as_os_str().as_bytes());
    let mut links = 0;
    while let Some(name) = names.pop() {
        match name.as_slice() {
            b"." => continue,
            b".." => {
                at.pop();
                continue;
            }
            _ => {}
        }
        let dir = at.last().map_or(root, AsFd::as_fd);
        let held = hold_any(dir, OsStr::from_bytes(&name))?;
        match held.kind {
            FileType::Symlink => {
                links += 1;
                if links > MAX_LINKS || on_proc(&held)? {
                    return Err(OpenError::Link);
                }
                let target = rustix::fs::readlinkat(&held, c"", Vec::new())
                    .map_err(system("read a link"))?;
                let target = target.as_bytes();
                if target.starts_with(b"/") {
                    at.clear();
                }
                push_names(&mut names, target);
            }
            FileType::Directory if at.len() < MAX_ROOT_DEPTH => at.push(held),
            FileType::Directory => {
                return Err(OpenError::System {
                    what: "follow a path through so many directories",
                    errno: Errno::NAMETOOLONG,
                });
            }
            _ if names.is_empty() => return held.open(FileType::RegularFile),
            kind => return Err(OpenError::Kind(kind)),
        }
    }
    Err(OpenError::Kind(FileType::Directory))
}

/// Puts the names of `path` before those that are still to come. A path
/// that ends with `/` names a directory: it gets the name `.` at its end.
fn push_names(names: &mut Vec<Vec<u8>>, path: &[u8]) {
    if path.ends_with(b"/") {
        names.push(b".".to_vec());
    }
    let parts = path.split(|b| *b == b'/').filter(|part| !part.is_empty());
    names.extend(parts.rev().map(<[u8]>::to_vec));
}

/// Whether a held link is one of a `/proc`.
fn on_proc(held: &Held) -> Result<bool, OpenError> {
    let system_of = rustix::fs::fstatfs(held).map_err(system("look at a link"))?;
    Ok(system_of.f_type == rustix::fs::PROC_SUPER_MAGIC)
}

#[cfg(test)]
mod tests;
