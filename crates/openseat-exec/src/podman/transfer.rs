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
//! *   [`OpDir::remove`] first closes the directory to the runtime user
//!     through its descriptor (mode 0700), so that nothing more can be
//!     added by its path, then removes it and what it holds through
//!     `transfer`'s descriptor, by the shim library's removal, which
//!     removes names only and follows no link, within a bound of passes
//!     and time ([`REMOVE_PASSES`], [`REMOVE_TIME`], C120(3)): what was
//!     added through a descriptor opened before cannot keep it going for
//!     ever. A directory it could not remove is kept, counted
//!     ([`Transfer::kept`]) and said. Dropping an [`OpDir`] does only a
//!     constant amount of work (the archive and the empty directory).
//!     [`Transfer::clean`] removes, at the Hub's start and in
//!     housekeeping, every operation directory a Hub left behind, reading
//!     `transfer`'s names as they come, with bounded memory and time
//!     ([`CLEAN_TIME`]).
//!
//! Everything here blocks on the file system: an `async` caller runs it
//! with `tokio::task::spawn_blocking` (as `maint` does), never on a thread
//! of the runtime.
//!
//! The paths of [`OpDir::path`] and [`OpDir::archive_path`] are only ever
//! written into a maintenance container's create body, as the place of
//! its mount and of the archive inside it (each mount is at the same path
//! inside as outside); the Hub itself never opens them by path.

use std::fmt;
use std::io::{self, BufReader, BufWriter, Read};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use openseat_shim::{Limits, Refusal, Summary, archive, walk};
use openseat_types::podman::Trees;
use rustix::fs::{AtFlags, FileType, Mode, OFlags, ResolveFlags};
use rustix::io::Errno;

/// The start of every operation directory's name.
pub const OP_PREFIX: &str = "op-";

/// The name of the one archive in an operation directory.
pub const ARCHIVE: &str = "archive.tar";

/// The answer `maint measure` writes into an operation directory: the
/// bytes and entries of a tree (4.3-K, K-15).
pub const SIZE: &str = "size";

/// An operation directory's mode (C90).
pub const OP_MODE: u32 = 0o770;

/// The mode of an archive the Hub writes (§3 "File work").
pub const ARCHIVE_MODE: u32 = 0o644;

/// The most passes (of at most 4096 names each) the Hub's removal of one
/// operation directory makes over **each** directory in it (C120(3),
/// C122(6)): counted per directory and per removal, never globally.
pub const REMOVE_PASSES: u64 = 1024;

/// The most directories the Hub's removal of one operation directory
/// enters (C122(6)). An operation directory holds one archive; more is
/// what the runtime user put there, and what the Hub gives up on is handed
/// to maintenance by the housekeeping (`podman::trees::housekeeping`).
pub const REMOVE_DIRS: u64 = 4096;

/// The longest the Hub's removal of one operation directory goes on.
pub const REMOVE_TIME: Duration = Duration::from_secs(10);

/// The longest the Hub's emptying of its own directory after a refused
/// archive goes on ([`to_hub`]); its passes and directories are counted
/// from the archive's limits (C122(6), review N5).
pub const UNPACKED_REMOVE_TIME: Duration = Duration::from_secs(300);

/// The longest [`Transfer::clean`] goes on, removals included; past it,
/// `transfer` cannot be cleaned and the kind's entry is unavailable.
pub const CLEAN_TIME: Duration = Duration::from_secs(120);

/// The most names of kept operation directories [`Cleaned`] holds; the
/// rest are counted only.
pub const KEPT_NAMES: usize = 16;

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

/// Opens the directory `relative` beneath `root` for looking at it only
/// (`O_PATH`), every name in the directory before it and no link followed
/// in any of them: `openat2` with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`,
/// or, on a kernel without it, one component at a time with `O_NOFOLLOW`.
/// `relative` holds plain names only. A link anywhere is `ELOOP` or
/// `ENOTDIR`.
pub(crate) fn open_dir_beneath_no_links(
    root: BorrowedFd<'_>,
    relative: &Path,
) -> Result<OwnedFd, Errno> {
    let look = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    if relative.as_os_str().is_empty()
        || !relative
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(Errno::INVAL);
    }
    match rustix::fs::openat2(
        root,
        relative,
        look,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    ) {
        Err(Errno::NOSYS) => {}
        opened => return opened,
    }
    let mut dir: Option<OwnedFd> = None;
    for part in relative.components() {
        let at = dir.as_ref().map_or(root, |d| d.as_fd());
        dir = Some(rustix::fs::openat(
            at,
            part.as_os_str(),
            look,
            Mode::empty(),
        )?);
    }
    dir.ok_or(Errno::INVAL)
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

/// The names of the live operation directories, shared by every handle.
type Live = Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>;

fn live_names(live: &Live) -> std::sync::MutexGuard<'_, std::collections::BTreeSet<String>> {
    live.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The kind's `transfer` directory, held open by the Hub.
#[derive(Debug)]
pub struct Transfer {
    dir: OwnedFd,
    /// Operation directories this Hub knows it left (C120(3)).
    kept: Arc<AtomicU64>,
    /// The names of operation directories an [`OpDir`] dropped without
    /// its removal had to keep, until [`Transfer::take_dropped`] says them
    /// (C122(5)); at most [`KEPT_NAMES`].
    dropped: Arc<std::sync::Mutex<Vec<String>>>,
    /// The names of the operation directories of operations under way in
    /// this process ([`OpDir`]s not yet removed or dropped):
    /// [`Transfer::clean`] skips them (C127(4)).
    live: Live,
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
    pub removed: u64,
    /// Operation directories of the Hub's that could not be removed
    /// (what maintenance wrote there and the Hub may not remove, or a
    /// removal past its bound).
    pub kept: u64,
    /// The first [`KEPT_NAMES`] of those, each with why.
    pub kept_names: Vec<(String, String)>,
    /// Operation directories of operations under way in this process,
    /// skipped (C127(4)).
    pub live: u64,
    /// Entries that are not the Hub's operation directories (another
    /// name, another kind, another owner): left as they are and counted,
    /// not kept (C120(3)). The runtime user can make entries in
    /// `transfer`; nothing reads them.
    pub foreign: u64,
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
            kept: Arc::new(AtomicU64::new(0)),
            dropped: Arc::default(),
            live: Arc::default(),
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

    /// A second handle on the same `transfer` (its descriptor duplicated,
    /// the count of kept directories shared): for blocking work on another
    /// thread.
    pub fn try_clone(&self) -> io::Result<Transfer> {
        Ok(Transfer {
            dir: self.dir.try_clone()?,
            kept: self.kept.clone(),
            dropped: self.dropped.clone(),
            live: self.live.clone(),
            path: self.path.clone(),
            mount: self.mount.clone(),
            hub_uid: self.hub_uid,
            group: self.group,
            runtime_uid: self.runtime_uid,
        })
    }

    /// How many operation directories this Hub knows it left: those it
    /// could not remove after their operation, or that [`Transfer::clean`]
    /// kept last. Each is counted until a later [`Transfer::clean`]
    /// removes it.
    pub fn kept(&self) -> u64 {
        self.kept.load(Ordering::Relaxed)
    }

    /// The names of the operation directories kept when their [`OpDir`]
    /// was dropped without its removal (an operation whose future was
    /// dropped, C122(5)) since the last call, at most [`KEPT_NAMES`]: for
    /// the housekeeping to report. Each is also counted in
    /// [`Transfer::kept`].
    pub fn take_dropped(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .dropped
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Opens the kept operation directory `name` to the runtime's group
    /// again (mode 0770, through a descriptor opened without following a
    /// link), so that a maintenance container can empty what the Hub could
    /// not (C122(6)): a subdirectory the runtime user made and closed.
    pub fn open_for_maintenance(&self, name: &str) -> io::Result<()> {
        if !is_op_name(name) {
            return Err(wrong(format!(
                "`{name}` is not an operation directory's name"
            )));
        }
        let dir = open_beneath(
            self.dir.as_fd(),
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NONBLOCK,
            Mode::empty(),
        )?;
        let stat = rustix::fs::fstat(&dir)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory
            || stat.st_uid != self.hub_uid
        {
            return Err(wrong(format!(
                "{} is not an operation directory of the Hub's",
                self.path.join(name).display()
            )));
        }
        rustix::fs::fchmod(&dir, Mode::from_bits_truncate(OP_MODE))?;
        Ok(())
    }

    /// Removes the kept operation directory `name` again, after
    /// maintenance emptied it, as [`OpDir::remove`] does; when it is gone
    /// it is no longer counted.
    pub fn remove_kept(&self, name: &str) -> io::Result<()> {
        if !is_op_name(name) {
            return Err(wrong(format!(
                "`{name}` is not an operation directory's name"
            )));
        }
        remove_op_dir(self.dir.as_fd(), name, None)?;
        let _ = self
            .kept
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
        Ok(())
    }

    /// Removes every operation directory a Hub left in `transfer` (at the
    /// Hub's start, before any operation, and in housekeeping when
    /// [`Transfer::kept`] is not 0): each entry named [`OP_PREFIX`]... that
    /// is a directory of the Hub's user and not one of an operation under
    /// way in this process (those are skipped, C127(4)), closed to the
    /// runtime user first,
    /// with what it holds, through the held descriptor, following no link,
    /// within [`REMOVE_PASSES`] and [`REMOVE_TIME`]. The names are read as
    /// they come, never all kept: anything else is counted and left.
    ///
    /// An error, when `transfer` cannot be read or the whole does not end
    /// within [`CLEAN_TIME`], means the transfer directory cannot be
    /// cleaned: the kind's entry is unavailable with that reason (C120(3)).
    /// It never blocks for longer.
    ///
    /// [`Transfer::kept`] is then changed by what the clean found, never
    /// overwritten: what was counted when it began is replaced by what it
    /// kept, and what operations counted meanwhile stays counted.
    pub fn clean(&self) -> io::Result<Cleaned> {
        let deadline = Instant::now() + CLEAN_TIME;
        let counted = self.kept.load(Ordering::SeqCst);
        let mut out = Cleaned::default();
        // A descriptor of its own: reading it moves its position.
        let listed = rustix::fs::openat(
            &self.dir,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| context(format_args!("cannot list {}", self.path.display()), e))?;
        let mut entries = rustix::fs::Dir::read_from(&listed)
            .map_err(|e| context(format_args!("cannot list {}", self.path.display()), e))?;
        while let Some(entry) = entries.read() {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "{} could not be cleaned within {} s ({} operation directories removed, \
                         {} kept, {} other entries so far)",
                        self.path.display(),
                        CLEAN_TIME.as_secs(),
                        out.removed,
                        out.kept,
                        out.foreign
                    ),
                ));
            }
            let entry = entry
                .map_err(|e| context(format_args!("cannot list {}", self.path.display()), e))?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            let Some(name) = std::str::from_utf8(name).ok().filter(|n| is_op_name(n)) else {
                out.foreign += 1;
                continue;
            };
            let ours = match rustix::fs::statat(&self.dir, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => {
                    FileType::from_raw_mode(stat.st_mode) == FileType::Directory
                        && stat.st_uid == self.hub_uid
                }
                // Removed meanwhile (a name the listing gives twice).
                Err(Errno::NOENT) => continue,
                Err(_) => false,
            };
            if !ours {
                out.foreign += 1;
                continue;
            }
            if live_names(&self.live).contains(name) {
                out.live += 1;
                continue;
            }
            match remove_op_dir(self.dir.as_fd(), name, None) {
                Ok(()) => out.removed += 1,
                Err(e) => {
                    out.kept += 1;
                    if out.kept_names.len() < KEPT_NAMES {
                        out.kept_names.push((name.to_owned(), e.to_string()));
                    }
                }
            }
        }
        let found = out.kept;
        let _ = self
            .kept
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |now| {
                Some(now.saturating_sub(counted).saturating_add(found))
            });
        Ok(out)
    }
}

/// Removes the operation directory `name` in `transfer`: closed to the
/// runtime user first (mode 0700, through `dir` if the caller holds it,
/// else through a descriptor opened here without following a link), then
/// removed within [`REMOVE_PASSES`] and [`REMOVE_TIME`].
fn remove_op_dir(
    transfer: BorrowedFd<'_>,
    name: &str,
    dir: Option<BorrowedFd<'_>>,
) -> io::Result<()> {
    let opened;
    let dir = match dir {
        Some(dir) => dir,
        None => {
            opened = match open_beneath(
                transfer,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NONBLOCK,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(e) if e.raw_os_error() == Some(Errno::NOENT.raw_os_error()) => return Ok(()),
                Err(e) => return Err(e),
            };
            opened.as_fd()
        }
    };
    rustix::fs::fchmod(dir, Mode::from_bits_truncate(0o700))?;
    walk::remove_within(
        transfer,
        std::ffi::OsStr::new(name),
        walk::Bound::within(REMOVE_PASSES, REMOVE_DIRS, REMOVE_TIME),
    )
}

/// Whether `name` is the name of an operation directory.
pub fn is_op_name(name: &str) -> bool {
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
    kept: Arc<AtomicU64>,
    dropped: Arc<std::sync::Mutex<Vec<String>>>,
    live: Live,
    removed: bool,
}

impl OpDir {
    /// Makes a new operation directory in `transfer` (see the module).
    pub fn make(transfer: &Transfer) -> io::Result<OpDir> {
        let name = format!("{OP_PREFIX}{}", random_hex()?);
        let parent = transfer.dir.try_clone()?;
        // Live before it is there: a clean never takes it for a left one.
        live_names(&transfer.live).insert(name.clone());
        let unlive = |e: io::Error| {
            live_names(&transfer.live).remove(&name);
            e
        };
        // A descriptor of `transfer` until the directory's own replaces it.
        let placeholder = transfer.dir.try_clone().map_err(unlive)?;
        rustix::fs::mkdirat(&parent, name.as_str(), Mode::from_bits_truncate(0o700))
            .map_err(|e| match e {
                Errno::EXIST => wrong(format!(
                    "{} already holds an entry named {name}, which the Hub did not make; it is \
                     not used",
                    transfer.path.display()
                )),
                e => context(
                    format_args!("cannot make a directory in {}", transfer.path.display()),
                    e,
                ),
            })
            .map_err(unlive)?;
        let mut op = OpDir {
            parent,
            parent_path: transfer.path.clone(),
            parent_mount: transfer.mount.clone(),
            name,
            dir: placeholder,
            runtime_uid: transfer.runtime_uid,
            kept: transfer.kept.clone(),
            dropped: transfer.dropped.clone(),
            live: transfer.live.clone(),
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

    /// The path of `maint measure`'s answer, as maintenance sees it.
    pub fn size_path(&self) -> PathBuf {
        self.path().join(SIZE)
    }

    /// The answer `maint measure` wrote ([`SIZE`]): read as an archive is,
    /// only a regular file with one name, of the runtime user, of at most
    /// 64 bytes, holding two numbers, the bytes and the entries of the
    /// tree. Anything else is an error that names the file.
    pub fn read_size(&self) -> io::Result<(u64, u64)> {
        let text = self.read_answer(64)?;
        let mut fields = text.split_whitespace().map(str::parse::<u64>);
        match (fields.next(), fields.next(), fields.next()) {
            (Some(Ok(bytes)), Some(Ok(entries)), None) => Ok((bytes, entries)),
            _ => Err(wrong(format!(
                "{} does not hold two numbers: `{}`",
                self.host_path().join(SIZE).display(),
                text.escape_debug()
            ))),
        }
    }

    /// The answer `maint measure-volume` wrote, read as
    /// [`OpDir::read_size`] reads.
    pub fn read_volume_size(&self) -> io::Result<openseat_shim::volume::Measured> {
        use openseat_shim::volume;
        let text = self.read_answer(volume::MAX_ANSWER_BYTES as u64)?;
        volume::Measured::parse(&text).ok_or_else(|| {
            wrong(format!(
                "{} does not hold what a volume was measured as",
                self.host_path().join(SIZE).display()
            ))
        })
    }

    /// At most `max` bytes of the answer [`SIZE`].
    fn read_answer(&self, max: u64) -> io::Result<String> {
        let shown = self.host_path().join(SIZE);
        let fd = open_beneath(
            self.dir.as_fd(),
            SIZE,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY,
            Mode::empty(),
        )
        .map_err(|e| context(format_args!("cannot open {}", shown.display()), e))?;
        let stat = rustix::fs::fstat(&fd)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || stat.st_nlink != 1
            || stat.st_uid != self.runtime_uid
        {
            return Err(wrong(format!(
                "{} is not a regular file with one name of the runtime user",
                shown.display()
            )));
        }
        let mut text = Vec::new();
        std::fs::File::from(fd).take(max).read_to_end(&mut text)?;
        Ok(String::from_utf8_lossy(&text).into_owned())
    }

    /// The directory's descriptor.
    pub fn fd(&self) -> BorrowedFd<'_> {
        self.dir.as_fd()
    }

    /// Removes the directory and what it holds, without following a link:
    /// closed to the runtime user first (mode 0700, through its
    /// descriptor), then within [`REMOVE_PASSES`] and [`REMOVE_TIME`]. A
    /// directory that could not be removed is kept and counted
    /// ([`Transfer::kept`]) until [`Transfer::clean`] removes it; the
    /// error says so.
    pub fn remove(mut self) -> io::Result<()> {
        self.removed = true;
        // No longer live once this ends (on drop): a directory kept is a
        // clean's from then on.
        remove_op_dir(self.parent.as_fd(), &self.name, Some(self.dir.as_fd())).map_err(|e| {
            self.kept.fetch_add(1, Ordering::Relaxed);
            context(
                format_args!(
                    "cannot remove {}; it is kept until the transfer directory is next cleaned",
                    self.host_path().display()
                ),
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

    /// The refusal a refused `maint pack` wrote beside the archive
    /// ([`archive::REFUSAL`]): read as an archive is, only a regular file
    /// with one name, of the runtime user, of at most a few KiB; its
    /// control characters shown escaped. `None` when there is none or it
    /// is not such a file. Its kind is its first field (C139(4)): a limit
    /// only when it starts [`archive::REFUSED_LIMIT`]; anything else is
    /// the content's.
    pub fn read_refusal(&self) -> Option<openseat_shim::Refusal> {
        let text = self.read_refusal_text()?;
        let (kind, reason) = match text.strip_prefix(archive::REFUSED_LIMIT) {
            Some(rest) => (openseat_shim::RefusalKind::Limit, rest),
            None => (
                openseat_shim::RefusalKind::Content,
                text.strip_prefix(archive::REFUSED_CONTENT).unwrap_or(&text),
            ),
        };
        Some(openseat_shim::Refusal {
            entry: String::new(),
            reason: reason.to_owned(),
            kind,
        })
    }

    fn read_refusal_text(&self) -> Option<String> {
        let fd = open_beneath(
            self.dir.as_fd(),
            archive::REFUSAL,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY,
            Mode::empty(),
        )
        .ok()?;
        let stat = rustix::fs::fstat(&fd).ok()?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || stat.st_nlink != 1
            || stat.st_uid != self.runtime_uid
        {
            return None;
        }
        let mut text = Vec::new();
        std::fs::File::from(fd)
            .take(4 * archive::REFUSAL_MAX as u64)
            .read_to_end(&mut text)
            .ok()?;
        let text: String = String::from_utf8_lossy(&text)
            .chars()
            .take(archive::REFUSAL_MAX)
            .flat_map(|c| {
                if c.is_control() {
                    c.escape_default().collect::<Vec<_>>()
                } else {
                    vec![c]
                }
            })
            .collect();
        (!text.trim().is_empty()).then(|| text.trim().to_owned())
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
    /// A constant amount of work, never a walk (C120(3)): the directory is
    /// closed to the runtime user, its archive and then the directory
    /// itself removed if it is empty; anything more is kept, counted for
    /// [`Transfer::clean`] and its name kept for the housekeeping to report
    /// ([`Transfer::take_dropped`], C122(5)).
    fn drop(&mut self) {
        if self.removed {
            live_names(&self.live).remove(&self.name);
            return;
        }
        let _ = rustix::fs::fchmod(&self.dir, Mode::from_bits_truncate(0o700));
        let _ = rustix::fs::unlinkat(&self.dir, ARCHIVE, AtFlags::empty());
        match rustix::fs::unlinkat(&self.parent, self.name.as_str(), AtFlags::REMOVEDIR) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(_) => {
                self.kept.fetch_add(1, Ordering::Relaxed);
                let mut dropped = self
                    .dropped
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if dropped.len() < KEPT_NAMES {
                    dropped.push(self.name.clone());
                }
            }
        }
        live_names(&self.live).remove(&self.name);
    }
}

/// Out of the runtime's tree (C90): reads the archive maintenance wrote
/// into `op` and unpacks it into the Hub's directory `into`, which must be
/// empty, as the Hub's own, by the archive's rules and within `limits`,
/// checking it again. The archive is removed whatever the outcome. On a
/// refusal, what was unpacked is removed again (each directory first
/// opened to the Hub, which owns it: an archive may leave one 0500 or
/// 0000), and `into` is left empty; when it cannot be, the error says so
/// beside the refusal (C120(6)). `into` is a directory of the Hub's own
/// tree (under its data directory, which the runtime cannot reach),
/// opened without following a link in any component.
pub fn to_hub(op: &OpDir, into: &Path, limits: Limits) -> Result<Summary, TransferError> {
    let done = (|| {
        let bound = archive_bound(limits);
        let target = open_dir_no_links(into)?;
        if !walk::is_empty(target.as_fd())? {
            return Err(TransferError::Io(wrong(format!(
                "{} is not empty; the archive is unpacked only into an empty directory",
                into.display()
            ))));
        }
        let file = op.open_archive(bound)?;
        let mut input = BufReader::new(file.take(bound));
        match archive::unpack(&mut input, target.as_fd(), limits) {
            Ok(summary) => Ok(summary),
            Err(refusal) => {
                let emptied = open_up(
                    target.as_fd(),
                    u64::from(limits.max_depth).saturating_add(1),
                )
                .and_then(|()| {
                    // The Hub's own tree, which only this unpacking wrote:
                    // bounded by the archive's own count of entries, per
                    // directory and in all, and by time (review N5).
                    let entries = limits.max_entries.saturating_add(1);
                    walk::empty_dir_within(
                        target.as_fd(),
                        walk::Bound::within(entries / 4096 + 2, entries, UNPACKED_REMOVE_TIME),
                    )
                });
                match emptied {
                    Ok(()) => Err(TransferError::Refused(refusal)),
                    Err(e) => Err(TransferError::Io(wrong(format!(
                        "the archive is refused: {refusal}; and what was unpacked into {} could \
                         not be removed: {e}; the caller removes that directory of the Hub's",
                        into.display()
                    )))),
                }
            }
        }
    })();
    let removed = op.remove_archive();
    let summary = done?;
    removed?;
    Ok(summary)
}

/// Gives every directory beneath `dir` (the Hub's own, just unpacked)
/// mode 0700, so that the Hub can empty it; `depth` levels at most. No
/// link is followed: only what `statat` without following shows as a
/// directory is changed, and opened with `O_NOFOLLOW`.
fn open_up(dir: BorrowedFd<'_>, depth: u64) -> io::Result<()> {
    if depth == 0 {
        return Ok(());
    }
    let listed = rustix::fs::openat(
        dir,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut entries = rustix::fs::Dir::read_from(&listed)?;
    while let Some(entry) = entries.read() {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_bytes() == b"." || name.to_bytes() == b".." {
            continue;
        }
        let stat = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => continue,
            Err(e) => return Err(e.into()),
        };
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            continue;
        }
        rustix::fs::chmodat(dir, name, Mode::from_bits_truncate(0o700), AtFlags::empty())?;
        let child = rustix::fs::openat(
            dir,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        open_up(child.as_fd(), depth - 1)?;
    }
    Ok(())
}

/// Removes the Hub's own directory `path` and everything beneath it,
/// without following a link: each directory beneath it is first given mode
/// 0700 (an archive may leave one 0500 or 0000), then the entries are
/// removed within the bounds of `limits` and [`UNPACKED_REMOVE_TIME`], and
/// the directory itself. A `path` not there is not an error. For the neutral
/// form of a space a move left in the Hub's `moving` directory (4.3-K).
pub fn remove_hub_tree(path: &Path, limits: Limits) -> io::Result<()> {
    let target = match open_dir_no_links(path) {
        Ok(target) => target,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    rustix::fs::fchmod(&target, Mode::from_bits_truncate(0o700))
        .map_err(|e| context(format_args!("cannot open {} up", path.display()), e))?;
    open_up(
        target.as_fd(),
        u64::from(limits.max_depth).saturating_add(1),
    )
    .map_err(|e| context(format_args!("cannot open {} up", path.display()), e))?;
    let entries = limits.max_entries.saturating_add(1);
    walk::empty_dir_within(
        target.as_fd(),
        walk::Bound::within(entries / 4096 + 2, entries, UNPACKED_REMOVE_TIME),
    )
    .map_err(|e| context(format_args!("cannot empty {}", path.display()), e))?;
    drop(target);
    match std::fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(context(format_args!("cannot remove {}", path.display()), e)),
    }
}

/// What the Hub's own tree `path` holds, by every rule of the archive of
/// a move and within `limits`, changing nothing: what [`from_hub_by`]
/// would write with [`archive::Rules::MOVE`], or its refusal, which names
/// the entry (C142(3)).
pub fn measure_hub_tree(path: &Path, limits: Limits) -> Result<Summary, TransferError> {
    let source = open_dir_no_links(path)?;
    archive::measure(source.as_fd(), limits).map_err(TransferError::Refused)
}

/// Syncs the file system of the Hub's own directory `path` (`syncfs`):
/// what was written into it is on the disk before another copy goes
/// (C142(2)).
pub fn sync_hub_tree(path: &Path) -> io::Result<()> {
    let dir = open_dir_no_links(path)?;
    rustix::fs::syncfs(&dir).map_err(|e| context(format_args!("cannot sync {}", path.display()), e))
}

/// Into the runtime's tree (C90): writes the Hub's tree `tree` as the one
/// archive of `op` ([`ARCHIVE`], mode 0644), by the archive's rules and
/// within `limits`, for maintenance to unpack. `tree` is a tree of the
/// Hub's own, opened without following a link in any component. A refused
/// tree leaves no archive.
pub fn from_hub(op: &OpDir, tree: &Path, limits: Limits) -> Result<Summary, TransferError> {
    from_hub_by(op, tree, limits, archive::Rules::TREE)
}

/// As [`from_hub`], refusing also what `rules` name.
pub fn from_hub_by(
    op: &OpDir,
    tree: &Path,
    limits: Limits,
    rules: archive::Rules,
) -> Result<Summary, TransferError> {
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
        let summary = archive::pack_by(source.as_fd(), &mut out, limits, rules)
            .map_err(TransferError::Refused)?;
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
