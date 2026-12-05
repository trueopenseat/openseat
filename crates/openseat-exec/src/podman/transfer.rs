//! What crosses between the Hub's trees and the runtime's (C77, C90): the
//! **operation directories** under the kind's `transfer` directory, and
//! the one archive each holds.
//!
//! `transfer` is the Hub's user's, with the runtime user's group, mode
//! 3730 (C89, C115(6)): the runtime user may make entries there, but may
//! not list it, and may not rename or remove an entry of the Hub's. The
//! runtime user is content's side, so everything it can reach is treated
//! as hostile here:
//!
//! *   [`Transfer::open`] opens `transfer` once, without following a link
//!     in any component of its path, and checks that it is the Hub's
//!     user's directory, sticky, closed to others. Every later operation
//!     works relative to that one descriptor; no path under `transfer` is
//!     ever resolved again.
//! *   [`OpDir::make`] gives each operation a directory of its own named
//!     `op-` and 32 hexadecimal digits from the kernel's random numbers
//!     (128 bits), so content cannot plant an entry there in advance. The
//!     directory is made with `mkdirat` (an entry already there under that
//!     name is a refusal, never reused), then opened relative to
//!     `transfer` with `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)`,
//!     or `O_NOFOLLOW | O_DIRECTORY` on a kernel without `openat2`, and
//!     checked: a directory, the Hub's user's, of the runtime's group
//!     (inherited from `transfer`), empty. It is then given mode 0770.
//! *   The archive in it is opened relative to the operation directory's
//!     descriptor, with `O_NOFOLLOW | O_NONBLOCK | O_NOCTTY`, and read only
//!     as a regular file with one link, of the expected owner, no larger
//!     than its limits allow ([`archive_bound`]). Its content is read by
//!     the shim library's archive rules ([`openseat_shim::archive`]):
//!     no link leading out, device, pipe, hard link or set-id bit, names
//!     inside the tree only, within the limits; a refusal names the entry.
//! *   [`OpDir::remove`] removes the directory and what it holds through
//!     `transfer`'s descriptor, by the shim library's removal, which
//!     removes names only and follows no link. [`Transfer::clean`] does
//!     the same at the Hub's start for every operation directory a Hub
//!     left behind.
//!
//! The paths of [`OpDir::path`] and [`OpDir::archive_path`] are only ever
//! written into a maintenance container's create body, as the place of
//! its mount and of the archive inside it (each mount is at the same path
//! inside as outside); the Hub itself never opens them by path.

use std::fmt;
use std::io::{self, BufReader, BufWriter, Read};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Component, Path, PathBuf};

use openseat_shim::{Limits, Refusal, Summary, archive, walk};
use openseat_types::podman::Trees;
use rustix::fs::{AtFlags, FileType, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;

/// The start of every operation directory's name.
pub const OP_PREFIX: &str = "op-";

/// The name of the one archive in an operation directory.
pub const ARCHIVE: &str = "archive.tar";

/// An operation directory's mode (C90).
pub const OP_MODE: u32 = 0o770;

/// The mode of an archive the Hub writes (§3 "File work").
pub const ARCHIVE_MODE: u32 = 0o644;

/// What went wrong with an operation directory or its archive.
#[derive(Debug)]
pub enum TransferError {
    /// A call of the system failed, or what was found is not what the
    /// Hub made or expects; says which.
    Io(io::Error),
    /// The archive or the tree is refused by the archive's rules; the
    /// refusal names the entry.
    Refused(Refusal),
}

impl fmt::Display for TransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransferError::Io(e) => write!(f, "{e}"),
            TransferError::Refused(r) => write!(f, "the archive is refused: {r}"),
        }
    }
}

impl std::error::Error for TransferError {}

impl From<io::Error> for TransferError {
    fn from(e: io::Error) -> Self {
        TransferError::Io(e)
    }
}

fn context(what: impl fmt::Display, e: impl Into<io::Error>) -> io::Error {
    let e: io::Error = e.into();
    io::Error::new(e.kind(), format!("{what}: {e}"))
}

fn wrong(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// The largest archive the Hub reads for `limits`: every byte of content,
/// a header and at most 511 bytes of padding for each entry and the top,
/// and the end blocks (one record of a common `tar`, 10,240 bytes).
pub fn archive_bound(limits: Limits) -> u64 {
    limits
        .max_bytes
        .saturating_add(limits.max_entries.saturating_add(1).saturating_mul(1024))
        .saturating_add(10_240)
}

/// 128 random bits from the kernel, as 32 hexadecimal digits.
pub(crate) fn random_hex() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    let mut filled = 0;
    while filled < bytes.len() {
        let rest = bytes.get_mut(filled..).unwrap_or(&mut []);
        match rustix::rand::getrandom(rest, rustix::rand::GetRandomFlags::empty()) {
            Ok(n) => filled += n,
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Opens the directory at the absolute `path` without following a link in
/// any of its components: `openat2` with `RESOLVE_NO_SYMLINKS` (which also
/// refuses the magic links of `/proc`), or, on a kernel without `openat2`
/// (before Linux 5.6), one component at a time with `O_NOFOLLOW`. A link
/// anywhere is `ELOOP`.
pub(crate) fn open_dir_no_links(path: &Path) -> io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NONBLOCK;
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a plain absolute path", path.display()),
        ));
    }
    match rustix::fs::openat2(
        rustix::fs::CWD,
        path,
        flags,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    ) {
        Err(Errno::NOSYS) => {}
        opened => {
            return opened.map_err(|e| context(format_args!("cannot open {}", path.display()), e));
        }
    }
    // Every directory on the way only looked up (`O_PATH`: search
    // permission is enough, as for `openat2`); the last one opened.
    let look = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let failed = |e| context(format_args!("cannot open {}", path.display()), e);
    let parts: Vec<_> = path.components().skip(1).collect();
    let Some((last, on_the_way)) = parts.split_last() else {
        return rustix::fs::open("/", flags, Mode::empty()).map_err(failed);
    };
    let mut dir = rustix::fs::open("/", look, Mode::empty()).map_err(failed)?;
    for part in on_the_way {
        dir = rustix::fs::openat(&dir, part.as_os_str(), look, Mode::empty()).map_err(failed)?;
    }
    rustix::fs::openat(
        &dir,
        last.as_os_str(),
        flags | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(failed)
}

/// Opens the single name `name` in `dir` with `flags`, never following a
/// link and never leaving `dir`: `openat2` with `RESOLVE_BENEATH |
/// RESOLVE_NO_SYMLINKS`, or `O_NOFOLLOW` on a kernel without it.
fn open_beneath(dir: BorrowedFd<'_>, name: &str, flags: OFlags, mode: Mode) -> io::Result<OwnedFd> {
    let flags = flags | OFlags::CLOEXEC;
    match rustix::fs::openat2(
        dir,
        name,
        flags,
        mode,
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    ) {
        Err(Errno::NOSYS) => Ok(rustix::fs::openat(
            dir,
            name,
            flags | OFlags::NOFOLLOW,
            mode,
        )?),
        opened => Ok(opened?),
    }
}

/// The kind's `transfer` directory, held open by the Hub.
#[derive(Debug)]
pub struct Transfer {
    dir: OwnedFd,
    path: PathBuf,
    /// Where the create bodies of maintenance name it: always the kind's
    /// `<DATA_ROOT>/transfer`, the only place their check admits.
    mount: PathBuf,
    /// The Hub's user, which owns `transfer` and every operation directory.
    hub_uid: u32,
    /// The runtime's group, `transfer`'s, which every operation directory
    /// inherits.
    group: u32,
    /// The runtime user, which owns what maintenance writes.
    runtime_uid: u32,
}

/// What [`Transfer::clean`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cleaned {
    /// Operation directories of the Hub's that were removed.
    pub removed: Vec<String>,
    /// Operation directories of the Hub's that could not be removed, each
    /// with why: what maintenance wrote there and the Hub may not remove.
    pub kept: Vec<(String, String)>,
    /// Entries that are not the Hub's operation directories (another
    /// name, another kind, another owner): left as they are. The runtime
    /// user can make entries in `transfer`; nothing reads them.
    pub foreign: Vec<String>,
}

impl Transfer {
    /// Opens `trees.transfer`, without following a link in any component of
    /// its path (the path is the set-up's, under the root-owned
    /// `/var/lib/openseat-podman`), and checks that it is a directory of
    /// the Hub's effective user, sticky and closed to others (C89,
    /// C115(6)). `runtime_uid` is the runtime user's host id: the owner of
    /// every archive maintenance writes.
    pub fn open(trees: &Trees, runtime_uid: u32) -> io::Result<Transfer> {
        let dir = open_dir_no_links(&trees.transfer)?;
        let stat = rustix::fs::fstat(&dir)?;
        let hub_uid = rustix::process::geteuid().as_raw();
        let shown = trees.transfer.display();
        if stat.st_uid != hub_uid {
            return Err(wrong(format!(
                "{shown} belongs to user {}, not to the Hub's user {hub_uid}; run the set-up \
                 again (openseat-hub containers setup --print)",
                stat.st_uid
            )));
        }
        let mode = stat.st_mode & 0o7777;
        if mode & 0o1000 == 0 || mode & 0o007 != 0 {
            return Err(wrong(format!(
                "{shown} has mode {mode:04o}: it must be sticky and closed to others (3730); run \
                 the set-up again (openseat-hub containers setup --print)"
            )));
        }
        Ok(Transfer {
            dir,
            path: trees.transfer.clone(),
            mount: Path::new(crate::podman::spec::DATA_ROOT).join("transfer"),
            hub_uid,
            group: stat.st_gid,
            runtime_uid,
        })
    }

    /// The path `transfer` was opened at.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Where the create bodies of maintenance name `transfer`: the kind's
    /// `/var/lib/openseat-podman/transfer`, which is [`Transfer::path`]
    /// but where the trees were given other roots (tests).
    pub fn mount_path(&self) -> &Path {
        &self.mount
    }

    /// Removes every operation directory a Hub left in `transfer` (at the
    /// Hub's start, before any operation): each entry named
    /// [`OP_PREFIX`]... that is a directory of the Hub's user, with what it
    /// holds, through the held descriptor, following no link. Anything
    /// else is left and listed.
    pub fn clean(&self) -> io::Result<Cleaned> {
        let mut out = Cleaned::default();
        let mut names = Vec::new();
        let mut entries = rustix::fs::Dir::read_from(&self.dir)
            .map_err(|e| context(format_args!("cannot list {}", self.path.display()), e))?;
        while let Some(entry) = entries.read() {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            names.push(String::from_utf8_lossy(name).into_owned());
        }
        for name in names {
            let ours = is_op_name(&name)
                && match rustix::fs::statat(&self.dir, name.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(stat) => {
                        FileType::from_raw_mode(stat.st_mode) == FileType::Directory
                            && stat.st_uid == self.hub_uid
                    }
                    Err(_) => false,
                };
            if !ours {
                out.foreign.push(name);
                continue;
            }
            match walk::remove(self.dir.as_fd(), std::ffi::OsStr::new(&name)) {
                Ok(()) => out.removed.push(name),
                Err(e) => out.kept.push((name, e.to_string())),
            }
        }
        Ok(out)
    }
}

/// Whether `name` is the name of an operation directory.
fn is_op_name(name: &str) -> bool {
    name.strip_prefix(OP_PREFIX).is_some_and(|rest| {
        rest.len() == 32 && rest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// One operation's directory under `transfer` (C90): the Hub's, 0770,
/// the runtime's group. It holds at most one archive, [`ARCHIVE`]. It is
/// removed with what it holds by [`OpDir::remove`], and, if it is dropped
/// without that, as far as it can be when dropped; [`Transfer::clean`]
/// removes what a stopped Hub left.
#[derive(Debug)]
pub struct OpDir {
    /// `transfer`, duplicated from the held descriptor.
    parent: OwnedFd,
    parent_path: PathBuf,
    parent_mount: PathBuf,
    name: String,
    dir: OwnedFd,
    runtime_uid: u32,
    removed: bool,
}

impl OpDir {
    /// Makes a new operation directory in `transfer` (see the module).
    pub fn make(transfer: &Transfer) -> io::Result<OpDir> {
        let name = format!("{OP_PREFIX}{}", random_hex()?);
        let parent = transfer.dir.try_clone()?;
        // A descriptor of `transfer` until the directory's own replaces it.
        let placeholder = transfer.dir.try_clone()?;
        rustix::fs::mkdirat(&parent, name.as_str(), Mode::from_bits_truncate(0o700)).map_err(
            |e| match e {
                Errno::EXIST => wrong(format!(
                    "{} already holds an entry named {name}, which the Hub did not make; it is \
                     not used",
                    transfer.path.display()
                )),
                e => context(
                    format_args!("cannot make a directory in {}", transfer.path.display()),
                    e,
                ),
            },
        )?;
        let mut op = OpDir {
            parent,
            parent_path: transfer.path.clone(),
            parent_mount: transfer.mount.clone(),
            name,
            dir: placeholder,
            runtime_uid: transfer.runtime_uid,
            removed: false,
        };
        // From here on a failure removes the directory (on drop).
        op.dir = open_beneath(
            op.parent.as_fd(),
            &op.name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|e| context(format_args!("cannot open {}", op.host_path().display()), e))?;
        let stat = rustix::fs::fstat(&op.dir)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
            || stat.st_uid != transfer.hub_uid
        {
            return Err(wrong(format!(
                "{} is not the directory the Hub just made",
                op.host_path().display()
            )));
        }
        if stat.st_gid != transfer.group {
            return Err(wrong(format!(
                "{} did not inherit the group {} of {}: the set-up's `transfer` must have the \
                 set-group-id bit (mode 3730)",
                op.host_path().display(),
                transfer.group,
                transfer.path.display()
            )));
        }
        if !walk::is_empty(op.dir.as_fd())? {
            return Err(wrong(format!(
                "{} is not empty although the Hub just made it",
                op.host_path().display()
            )));
        }
        rustix::fs::fchmod(&op.dir, Mode::from_bits_truncate(OP_MODE))?;
        Ok(op)
    }

    /// The directory's name in `transfer`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Its path: where maintenance mounts it (the same path inside the
    /// container as outside). The Hub never opens it by this path.
    pub fn path(&self) -> PathBuf {
        self.parent_mount.join(&self.name)
    }

    /// Its path on the host, for messages: [`OpDir::path`] but where the
    /// trees were given other roots (tests).
    pub fn host_path(&self) -> PathBuf {
        self.parent_path.join(&self.name)
    }

    /// The archive's path, as maintenance sees it.
    pub fn archive_path(&self) -> PathBuf {
        self.path().join(ARCHIVE)
    }

    /// The directory's descriptor.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.dir.as_fd()
    }

    /// Removes the directory and what it holds, without following a link.
    pub fn remove(mut self) -> io::Result<()> {
        self.removed = true;
        walk::remove(self.parent.as_fd(), std::ffi::OsStr::new(&self.name)).map_err(|e| {
            context(
                format_args!("cannot remove {}", self.host_path().display()),
                e,
            )
        })
    }

    /// Removes the archive, if there is one.
    pub fn remove_archive(&self) -> io::Result<()> {
        match rustix::fs::unlinkat(&self.dir, ARCHIVE, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => Ok(()),
            Err(e) => Err(context(
                format_args!("cannot remove {}", self.host_path().join(ARCHIVE).display()),
                e,
            )),
        }
    }

    /// Opens the archive maintenance wrote: no link, a regular file with
    /// one link, owned by the runtime user, of at most `bound` bytes.
    fn open_archive(&self, bound: u64) -> io::Result<std::fs::File> {
        let fd = open_beneath(
            self.dir.as_fd(),
            ARCHIVE,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY,
            Mode::empty(),
        )
        .map_err(|e| {
            context(
                format_args!("cannot open {}", self.host_path().join(ARCHIVE).display()),
                e,
            )
        })?;
        let stat = rustix::fs::fstat(&fd)?;
        let shown = self.host_path().join(ARCHIVE);
        let shown = shown.display();
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(wrong(format!("{shown} is not a regular file")));
        }
        if stat.st_nlink != 1 {
            return Err(wrong(format!(
                "{shown} has {} names; an archive has one",
                stat.st_nlink
            )));
        }
        if stat.st_uid != self.runtime_uid {
            return Err(wrong(format!(
                "{shown} belongs to user {}, not to the runtime user {}",
                stat.st_uid, self.runtime_uid
            )));
        }
        let size = u64::try_from(stat.st_size).unwrap_or(u64::MAX);
        if size > bound {
            return Err(wrong(format!(
                "{shown} has {size} bytes, more than the {bound} its limits allow"
            )));
        }
        Ok(std::fs::File::from(fd))
    }
}

impl Drop for OpDir {
    fn drop(&mut self) {
        if !self.removed {
            let _ = walk::remove(self.parent.as_fd(), std::ffi::OsStr::new(&self.name));
        }
    }
}

/// Out of the runtime's tree (C90): reads the archive maintenance wrote
/// into `op` and unpacks it into the Hub's empty directory `into`, as the
/// Hub's own, by the archive's rules and within `limits`, checking it
/// again. The archive is removed whatever the outcome; on a refusal what
/// was unpacked is removed too, and `into` is left empty. `into` is a
/// directory of the Hub's own tree (under its data directory, which the
/// runtime cannot reach), opened without following a link in any
/// component.
pub fn to_hub(op: &OpDir, into: &Path, limits: Limits) -> Result<Summary, TransferError> {
    let done = (|| {
        let bound = archive_bound(limits);
        let file = op.open_archive(bound)?;
        let target = open_dir_no_links(into)?;
        let mut input = BufReader::new(file.take(bound));
        let unpacked = archive::unpack(&mut input, target.as_fd(), limits);
        if unpacked.is_err() {
            let _ = walk::empty_dir(target.as_fd());
        }
        unpacked.map_err(TransferError::Refused)
    })();
    let removed = op.remove_archive();
    let summary = done?;
    removed?;
    Ok(summary)
}

/// Into the runtime's tree (C90): writes the Hub's tree `tree` as the one
/// archive of `op` ([`ARCHIVE`], mode 0644), by the archive's rules and
/// within `limits`, for maintenance to unpack. `tree` is a tree of the
/// Hub's own, opened without following a link in any component. A refused
/// tree leaves no archive.
pub fn from_hub(op: &OpDir, tree: &Path, limits: Limits) -> Result<Summary, TransferError> {
    let source = open_dir_no_links(tree)?;
    let fd = open_beneath(
        op.dir.as_fd(),
        ARCHIVE,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOCTTY,
        Mode::from_bits_truncate(0o600),
    )
    .map_err(|e| {
        context(
            format_args!("cannot make {}", op.host_path().join(ARCHIVE).display()),
            e,
        )
    })?;
    let written = (|| {
        rustix::fs::fchmod(&fd, Mode::from_bits_truncate(ARCHIVE_MODE)).map_err(io::Error::from)?;
        let mut out = BufWriter::new(std::fs::File::from(fd));
        let summary =
            archive::pack(source.as_fd(), &mut out, limits).map_err(TransferError::Refused)?;
        let file = out
            .into_inner()
            .map_err(|e| TransferError::Io(e.into_error()))?;
        file.sync_all()?;
        Ok(summary)
    })();
    if written.is_err() {
        let _ = op.remove_archive();
    }
    written
}
