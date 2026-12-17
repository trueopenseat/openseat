//! The Hub's own work on the shared volume of the `kubernetes` kind
//! (stage 6, piece 6.1-D3; design §5, C29, C55).
//!
//! The Hub has the volume mounted whole, as its data directory; a pod has
//! single directories of it. What the Hub does there follows four rules:
//!
//! *   **Every directory a pod mounts is made by the Hub, before the
//!     pod**, as the Hub's own user, with the volume's group and the mode
//!     [`DIR_MODE`](super::kind::DIR_MODE) ([`Volume::make_dir`]). A
//!     directory that is there and is not the Hub's is never taken over.
//! *   **No link is followed.** From the data directory down every name is
//!     opened in the directory before it with `O_NOFOLLOW`: beneath the
//!     data directory is where content writes.
//! *   **Each piece of work is one call in a guarded thread** with a time
//!     limit (S5 C74), so that a volume that does not answer holds no
//!     thread of the runtime. A tree is removed off the runtime's threads
//!     within a bound of its own.
//! *   **A file is looked for anew at each look** (S5 C69, C72): a log is
//!     read by opening it again, its directory first, and a reader on
//!     another node sees what the writer's node has synced.
//!
//! The Hub removes directories itself. Where it cannot, because a writer
//! took the group's rights away, [`Removal::Denied`] says so, and a
//! maintenance pod empties the directory as that writer
//! ([`super::maintenance`]).

use crate::logs::{LogLine, LogStream};
use openseat_shim::walk;
use openseat_shim::{Limits, Refusal, Summary};
use openseat_types::shared::files;
use rustix::fs::{AtFlags, Mode, OFlags};
use rustix::io::Errno;
use std::ffi::OsString;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use tokio::sync::mpsc;

/// How long the removal of one tree may take.
pub const REMOVE_LIMIT: Duration = Duration::from_secs(600);

/// How many user ids [`Volume::writers`] names at most.
const WRITERS_MOST: usize = 8;

/// How many entries [`Volume::writers`] looks at at most.
const WRITERS_ENTRIES: usize = 100_000;

const DIR: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

/// The shared volume as the Hub has it mounted.
#[derive(Clone, Debug)]
pub struct Volume {
    root: PathBuf,
    /// The user the Hub runs as: the owner of every directory it makes.
    hub_uid: u32,
    /// The group the volume is set up for.
    group: u32,
}

/// How the removal of a tree ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Removal {
    /// Nothing is left at the path.
    Gone,
    /// The Hub may not remove something in it: its writer took the
    /// group's rights away. The text names the entry, for the Hub's log.
    Denied(String),
}

fn names_of(root: &Path, path: &Path) -> io::Result<Vec<OsString>> {
    let outside = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a directory of the volume", path.display()),
        )
    };
    let rest = path.strip_prefix(root).map_err(|_| outside())?;
    let names: Vec<OsString> = rest
        .components()
        .map(|c| match c {
            Component::Normal(name) => Some(name.to_owned()),
            _ => None,
        })
        .collect::<Option<_>>()
        .ok_or_else(outside)?;
    if names.is_empty() {
        return Err(outside());
    }
    Ok(names)
}

fn open_root(root: &Path) -> io::Result<OwnedFd> {
    Ok(rustix::fs::open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?)
}

/// Opens the directory `names` beneath `root`, every name in the
/// directory before it and no link followed.
fn open_beneath(root: &Path, names: &[OsString]) -> io::Result<OwnedFd> {
    let mut dir = open_root(root)?;
    for name in names {
        dir = rustix::fs::openat(&dir, name.as_os_str(), DIR, Mode::empty())?;
    }
    Ok(dir)
}

/// Whether the error is the system's refusal for want of rights: by its
/// kind and its number, never by its words. The shim's walk keeps the
/// kind of the call that failed.
fn is_denied(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::PermissionDenied
        || matches!(
            e.raw_os_error().map(Errno::from_raw_os_error),
            Some(Errno::ACCESS | Errno::PERM)
        )
}

fn remove_tree_now(root: &Path, names: &[OsString]) -> io::Result<Removal> {
    let Some((last, parents)) = names.split_last() else {
        return Ok(Removal::Gone);
    };
    let parent = match open_beneath(root, parents) {
        Ok(parent) => parent,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Removal::Gone),
        Err(e) => return Err(e),
    };
    let bound = walk::Bound::within(u64::MAX, u64::MAX, REMOVE_LIMIT);
    match walk::remove_within(parent.as_fd(), last.as_os_str(), bound) {
        Ok(()) => Ok(Removal::Gone),
        Err(e) if is_denied(&e) => Ok(Removal::Denied(e.to_string())),
        Err(e) => Err(e),
    }
}

/// Appends `bytes` to the run's log file `log` (made, with its directory,
/// when it is not there; no link followed, synced). The work of its own
/// thread, behind the gate of `hub.lock` (C89): asked at the issue, and
/// again when the thread begins.
pub async fn append_log(log: PathBuf, bytes: Vec<u8>) -> io::Result<()> {
    files::gate()?;
    tokio::task::spawn_blocking(move || -> io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        files::gate()?;
        if let Some(parent) = log.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o640)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(&log)?;
        file.write_all(&bytes)?;
        file.sync_data()
    })
    .await
    .map_err(io::Error::other)?
}

impl Volume {
    pub fn new(root: impl Into<PathBuf>, hub_uid: u32, group: u32) -> Volume {
        Volume {
            root: root.into(),
            hub_uid,
            group,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn hub_uid(&self) -> u32 {
        self.hub_uid
    }

    pub fn group(&self) -> u32 {
        self.group
    }

    /// Makes the directory `path` of the volume as the Hub makes every
    /// directory a pod mounts (C55): the Hub's own, the volume's group,
    /// mode `2770`. Every directory on the way that is missing is made
    /// the same way. A directory that is there is left as it is; one at
    /// `path` itself that is not the Hub's with the volume's group is an
    /// error, and so is a link anywhere on the way.
    pub async fn make_dir(&self, path: &Path) -> io::Result<()> {
        let names = names_of(&self.root, path)?;
        let this = self.clone();
        files::call(move || this.make_dir_now(&names)).await
    }

    /// [`Volume::make_dir`] in the calling thread: for a guarded call
    /// that does more (one made under the claims' lock).
    pub fn make_dir_blocking(&self, path: &Path) -> io::Result<()> {
        let names = names_of(&self.root, path)?;
        self.make_dir_now(&names)
    }

    fn make_dir_now(&self, names: &[OsString]) -> io::Result<()> {
        let mode = Mode::from_bits_truncate(super::kind::DIR_MODE);
        let mut dir = open_root(&self.root)?;
        let mut made = false;
        for name in names {
            made = match rustix::fs::mkdirat(
                &dir,
                name.as_os_str(),
                Mode::from_bits_truncate(0o770),
            ) {
                Ok(()) => true,
                Err(Errno::EXIST) => false,
                Err(e) => return Err(e.into()),
            };
            let next = rustix::fs::openat(&dir, name.as_os_str(), DIR, Mode::empty())?;
            if made {
                // The group first: a change of group clears the
                // set-group-id bit.
                rustix::fs::fchown(&next, None, Some(rustix::fs::Gid::from_raw(self.group)))?;
                rustix::fs::fchmod(&next, mode)?;
            }
            dir = next;
        }
        if !made {
            let stat = rustix::fs::fstat(&dir)?;
            if stat.st_uid != self.hub_uid || stat.st_gid != self.group {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "a directory is there that belongs to {}:{} and not to {}:{}: the Hub \
                         did not make it",
                        stat.st_uid, stat.st_gid, self.hub_uid, self.group
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Whether something lies at `path`, itself not followed if it is a
    /// link. The directory that holds it is opened first (S5 C69).
    pub async fn is_there(&self, path: &Path) -> io::Result<bool> {
        let names = names_of(&self.root, path)?;
        let root = self.root.clone();
        files::call(move || {
            let Some((last, parents)) = names.split_last() else {
                return Ok(false);
            };
            let parent = match open_beneath(&root, parents) {
                Ok(parent) => parent,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e),
            };
            match rustix::fs::statat(&parent, last.as_os_str(), AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => Ok(true),
                Err(Errno::NOENT) => Ok(false),
                Err(e) => Err(e.into()),
            }
        })
        .await
    }

    /// Removes `path` and everything beneath it, following no link: the
    /// directory that holds it is opened by its names from the data
    /// directory, and only names inside the tree are removed. Nothing
    /// there is `Gone`. Off the runtime's threads, and given up at
    /// [`REMOVE_LIMIT`].
    pub async fn remove_tree(&self, path: &Path) -> io::Result<Removal> {
        let names = names_of(&self.root, path)?;
        let root = self.root.clone();
        // The gate of `hub.lock` (C89): at the issue, and again when the
        // thread begins the work.
        files::gate()?;
        tokio::task::spawn_blocking(move || {
            files::gate()?;
            remove_tree_now(&root, &names)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Removes the directory `path` if it is there and is **not** the
    /// Hub's (C55): one the node made, as root, for a pod whose
    /// directory was missing. It holds nothing, or what that pod wrote
    /// before it was deleted. A directory of the Hub's own is left, and
    /// the answer is `false`; so is nothing at all.
    pub async fn remove_stray(&self, path: &Path) -> io::Result<bool> {
        let names = names_of(&self.root, path)?;
        let this = self.clone();
        let stray = files::call(move || {
            let Some((last, parents)) = names.split_last() else {
                return Ok(false);
            };
            let parent = match open_beneath(&this.root, parents) {
                Ok(parent) => parent,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e),
            };
            match rustix::fs::statat(&parent, last.as_os_str(), AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => Ok(rustix::fs::FileType::from_raw_mode(stat.st_mode).is_dir()
                    && (stat.st_uid != this.hub_uid || stat.st_gid != this.group)),
                Err(Errno::NOENT) => Ok(false),
                Err(e) => Err(e.into()),
            }
        })
        .await?;
        if !stray {
            return Ok(false);
        }
        match self.remove_tree(path).await? {
            Removal::Gone => Ok(true),
            Removal::Denied(why) => Err(io::Error::new(io::ErrorKind::PermissionDenied, why)),
        }
    }

    /// The user ids, other than the Hub's, that own something in the tree
    /// at `path`: whose rights a maintenance pod needs to remove what the
    /// Hub cannot. What cannot be entered is not looked into; its own
    /// owner is named. At most a few ids, from a bounded look.
    pub async fn writers(&self, path: &Path) -> io::Result<Vec<u32>> {
        let names = names_of(&self.root, path)?;
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.writers_now(&names))
            .await
            .map_err(io::Error::other)?
    }

    fn writers_now(&self, names: &[OsString]) -> io::Result<Vec<u32>> {
        let top = match open_beneath(&self.root, names) {
            Ok(top) => top,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut found = Vec::new();
        let mut left = WRITERS_ENTRIES;
        self.writers_in(top.as_fd(), 0, &mut found, &mut left);
        Ok(found)
    }

    fn writers_in(&self, dir: BorrowedFd<'_>, depth: u32, found: &mut Vec<u32>, left: &mut usize) {
        use std::os::unix::ffi::OsStrExt;
        if depth > openseat_shim::DEPTH_CEILING {
            return;
        }
        let Ok(list) = rustix::fs::Dir::read_from(dir) else {
            return;
        };
        for entry in list.flatten() {
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            if *left == 0 || found.len() >= WRITERS_MOST {
                return;
            }
            *left -= 1;
            let name = std::ffi::OsStr::from_bytes(name);
            let Ok(stat) = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) else {
                continue;
            };
            if stat.st_uid != self.hub_uid && !found.contains(&stat.st_uid) {
                found.push(stat.st_uid);
            }
            if rustix::fs::FileType::from_raw_mode(stat.st_mode).is_dir()
                && let Ok(child) = rustix::fs::openat(dir, name, DIR, Mode::empty())
            {
                self.writers_in(child.as_fd(), depth + 1, found, left);
            }
        }
    }

    /// Stage 1's checks of the tree at `path`, by the Hub itself (§5
    /// "Finishing"): the directory that holds it is opened first, no
    /// link is followed, and the counts are what the agent's are compared
    /// with.
    pub async fn check_tree(
        &self,
        path: &Path,
        limits: Limits,
    ) -> io::Result<Result<Summary, Refusal>> {
        let names = names_of(&self.root, path)?;
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || {
            let top = open_beneath(&root, &names)?;
            Ok(walk::check(top.as_fd(), limits))
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Writes `bytes` as the file `name` in the directory `dir` of the
    /// volume, new or in place of a file of that name, readable by the
    /// volume's group, and synced. No link is followed, at `name` either.
    pub async fn write_file(&self, dir: &Path, name: &str, bytes: Vec<u8>) -> io::Result<()> {
        let (this, dir, name) = (self.clone(), dir.to_path_buf(), name.to_owned());
        files::call(move || this.write_file_blocking(&dir, &name, &bytes)).await
    }

    /// [`Volume::write_file`] in the calling thread: for a guarded call
    /// that does more (one made under the claims' lock).
    pub fn write_file_blocking(&self, dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
        let names = names_of(&self.root, dir)?;
        let (root, group) = (&self.root, self.group);
        let dir = open_beneath(root, &names)?;
        match rustix::fs::unlinkat(&dir, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(e) => return Err(e.into()),
        }
        let fd = rustix::fs::openat(
            &dir,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_bits_truncate(0o640),
        )?;
        rustix::fs::fchown(&fd, None, Some(rustix::fs::Gid::from_raw(group)))?;
        rustix::fs::fchmod(&fd, Mode::from_bits_truncate(0o640))?;
        let file = std::fs::File::from(fd);
        file.write_all_at(bytes, 0)?;
        file.sync_all()?;
        rustix::fs::fsync(&dir)?;
        Ok(())
    }

    /// Reads the log `name` in the directory `dir` of the volume from a
    /// byte offset, as [`crate::logs::read`] does, by this module's
    /// rules: at each look the directory is opened again by its names
    /// from the data directory and the file in it with `O_NOFOLLOW`
    /// (S5 C69, C72). A log's directory is mounted in a pod; what lies
    /// there in place of the log is the pod's to choose, so a link is
    /// not followed and anything but a regular file is not read: the
    /// stream ends.
    pub fn read_log(&self, dir: &Path, name: &str, from: u64, follow: bool) -> LogStream {
        let (tx, rx) = mpsc::channel(256);
        let root = self.root.clone();
        let (dir, name) = (dir.to_path_buf(), name.to_owned());
        tokio::spawn(async move {
            // An error ends the stream; the reader sees a log that stops.
            let _ = pump(&root, &dir, &name, from, follow, &tx).await;
        });
        LogStream::from_receiver(rx)
    }
}

/// The deepest tree a run's copy of its bundle or the take of its output
/// goes.
const RUN_DEPTH: usize = crate::runs::MAX_DEPTH;

impl Volume {
    /// Copies the bundle at `from`, a tree of the volume the Hub wrote,
    /// into the directory `to`, which the Hub made and no pod has mounted
    /// yet: a run's working copy (piece 6.2-A). Every directory is made as
    /// the Hub makes those a pod mounts (the volume's group, `2770`), and
    /// every file is the group's to read and write, so that the run's
    /// user, another user of the group, works in it. With `params`, the
    /// file of the run's parameters is written at its top, new: an entry
    /// of that name in the bundle is an error. Nothing but directories
    /// and regular files is copied, and no link is followed.
    pub async fn copy_bundle(
        &self,
        from: &Path,
        to: &Path,
        params: Option<String>,
    ) -> io::Result<()> {
        let source = names_of(&self.root, from)?;
        let target = names_of(&self.root, to)?;
        let (root, group) = (self.root.clone(), self.group);
        files::gate()?;
        tokio::task::spawn_blocking(move || {
            files::gate()?;
            let src = open_beneath(&root, &source)?;
            let dst = open_beneath(&root, &target)?;
            copy_dir(src.as_fd(), dst.as_fd(), group, 0)?;
            if let Some(values) = params {
                let name = openseat_types::params::FILE_NAME;
                let fd = rustix::fs::openat(
                    &dst,
                    name,
                    OFlags::WRONLY
                        | OFlags::CREATE
                        | OFlags::EXCL
                        | OFlags::NOFOLLOW
                        | OFlags::CLOEXEC,
                    Mode::from_bits_truncate(0o640),
                )
                .map_err(|e| {
                    if e == Errno::EXIST {
                        io::Error::other(format!(
                            "the bundle has an entry `{name}` at its top, where the Hub writes \
                             the values of the parameters; rename or remove it and deploy again"
                        ))
                    } else {
                        io::Error::from(e)
                    }
                })?;
                rustix::fs::fchown(&fd, None, Some(rustix::fs::Gid::from_raw(group)))?;
                rustix::fs::fchmod(&fd, Mode::from_bits_truncate(0o640))?;
                let file = std::fs::File::from(fd);
                file.write_all_at(values.as_bytes(), 0)?;
                file.sync_all()?;
            }
            Ok(())
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Copies the tree at `from` (a run's output, which its pod no longer
    /// writes) into `into`, a directory the Hub makes anew, as the Hub's
    /// own: by the tree rules and within `limits`, no link followed and
    /// every file read through a descriptor opened without following one
    /// (S5 C69). Answers what the copy holds, read back from it, with
    /// its regular files and their sizes, or why the tree was refused; a
    /// refusal leaves `into` for the caller to remove.
    pub async fn take_tree(
        &self,
        from: &Path,
        into: &Path,
        limits: Limits,
    ) -> io::Result<Result<(Summary, Vec<walk::FileEntry>), Refusal>> {
        let source = names_of(&self.root, from)?;
        let target = names_of(&self.root, into)?;
        let root = self.root.clone();
        files::gate()?;
        tokio::task::spawn_blocking(move || {
            files::gate()?;
            let src = open_beneath(&root, &source)?;
            let Some((last, parents)) = target.split_last() else {
                return Err(io::Error::other("the copy has no place"));
            };
            let parent = open_beneath(&root, parents)?;
            walk::remove(parent.as_fd(), last.as_os_str())?;
            rustix::fs::mkdirat(&parent, last.as_os_str(), Mode::from_bits_truncate(0o700))?;
            let dst = rustix::fs::openat(&parent, last.as_os_str(), DIR, Mode::empty())?;
            let (reader, mut writer) = std::io::pipe()?;
            let packed = std::thread::scope(|scope| {
                let packing = scope.spawn(move || {
                    let packed = openseat_shim::archive::pack(src.as_fd(), &mut writer, limits);
                    drop(writer);
                    packed
                });
                let mut reader = reader;
                let unpacked = openseat_shim::archive::unpack(&mut reader, dst.as_fd(), limits);
                // What is left unread ends the packer's writes.
                drop(reader);
                let Ok(packed) = packing.join() else {
                    return Err(io::Error::other("the copy's packer failed"));
                };
                // The packer's refusal names what the tree holds; the
                // unpacker's follows from it.
                Ok(packed.and(unpacked))
            })?;
            if let Err(refusal) = packed {
                return Ok(Err(refusal));
            }
            Ok(walk::list_files(dst.as_fd(), limits))
        })
        .await
        .map_err(io::Error::other)?
    }

    /// Renames the entry `from` to `to`, both in one directory of the
    /// volume, no link followed on the way; an empty directory at `to` is
    /// replaced.
    pub async fn rename_in(&self, dir: &Path, from: &str, to: &str) -> io::Result<()> {
        let names = names_of(&self.root, dir)?;
        let root = self.root.clone();
        let (from, to) = (from.to_owned(), to.to_owned());
        files::call(move || {
            let dir = open_beneath(&root, &names)?;
            rustix::fs::renameat(&dir, from.as_str(), &dir, to.as_str())?;
            rustix::fs::fsync(&dir)?;
            Ok(())
        })
        .await
    }

    /// Up to `most` bytes of the file `name` in the directory `dir` from
    /// `at`, and the file's length, by the rules of [`Volume::read_log`]:
    /// `None` when it, or its directory, is not there.
    pub async fn read_bytes(
        &self,
        dir: &Path,
        name: &str,
        at: u64,
        most: usize,
    ) -> io::Result<Option<(u64, Vec<u8>)>> {
        let names = names_of(&self.root, dir)?;
        let root = self.root.clone();
        let name = name.to_owned();
        files::call(move || look(&root, &names, &name, at, most)).await
    }
}

/// Copies the directory `src` into the empty directory `dst`, as
/// [`Volume::copy_bundle`] says.
fn copy_dir(src: BorrowedFd<'_>, dst: BorrowedFd<'_>, group: u32, depth: usize) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    if depth > RUN_DEPTH {
        return Err(io::Error::other(format!(
            "the bundle is deeper than {RUN_DEPTH} directories"
        )));
    }
    let gid = Some(rustix::fs::Gid::from_raw(group));
    for entry in rustix::fs::Dir::read_from(src)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let name = std::ffi::OsStr::from_bytes(name);
        let stat = rustix::fs::statat(src, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let kind = rustix::fs::FileType::from_raw_mode(stat.st_mode);
        if kind.is_dir() {
            rustix::fs::mkdirat(dst, name, Mode::from_bits_truncate(0o770))?;
            let made = rustix::fs::openat(dst, name, DIR, Mode::empty())?;
            // The group first: a change of group clears the bit.
            rustix::fs::fchown(&made, None, gid)?;
            rustix::fs::fchmod(&made, Mode::from_bits_truncate(super::kind::DIR_MODE))?;
            let inner = rustix::fs::openat(src, name, DIR, Mode::empty())?;
            copy_dir(inner.as_fd(), made.as_fd(), group, depth + 1)?;
        } else if kind.is_file() {
            let from = rustix::fs::openat(
                src,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
            )?;
            let to = rustix::fs::openat(
                dst,
                name,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_bits_truncate(0o600),
            )?;
            let mut from = std::fs::File::from(from);
            let mut to = std::fs::File::from(to);
            std::io::copy(&mut from, &mut to)?;
            rustix::fs::fchown(&to, None, gid)?;
            rustix::fs::fchmod(
                &to,
                Mode::from_bits_truncate((stat.st_mode & 0o777) | 0o660),
            )?;
        } else {
            return Err(io::Error::other(format!(
                "`{}` in the bundle is neither a file nor a directory",
                name.to_string_lossy()
            )));
        }
    }
    Ok(())
}

/// One look at a log: its length, and up to `most` bytes from `at`.
/// `None` when the log, or its directory, is not there.
fn look(
    root: &Path,
    names: &[OsString],
    name: &str,
    at: u64,
    most: usize,
) -> io::Result<Option<(u64, Vec<u8>)>> {
    let dir = match open_beneath(root, names) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let fd = match rustix::fs::openat(
        &dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let stat = rustix::fs::fstat(&fd)?;
    if !rustix::fs::FileType::from_raw_mode(stat.st_mode).is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the log is not a regular file",
        ));
    }
    let len = u64::try_from(stat.st_size).unwrap_or(0);
    if at >= len {
        return Ok(Some((len, Vec::new())));
    }
    let file = std::fs::File::from(fd);
    let mut chunk = vec![0u8; most.min((len - at) as usize)];
    let n = file.read_at(&mut chunk, at)?;
    chunk.truncate(n);
    Ok(Some((len, chunk)))
}

async fn pump(
    root: &Path,
    dir: &Path,
    name: &str,
    mut offset: u64,
    follow: bool,
    tx: &mpsc::Sender<LogLine>,
) -> io::Result<()> {
    let names = names_of(root, dir)?;
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let mut read_any = false;
        loop {
            let (root, names, name) = (root.to_path_buf(), names.clone(), name.to_owned());
            let at = offset + pending.len() as u64;
            let looked =
                files::call(move || look(&root, &names, &name, at, crate::logs::READ_BYTES))
                    .await?;
            let Some((len, chunk)) = looked else { break };
            // Shorter than what was read: rotated, and read again from
            // its beginning.
            if len < offset {
                offset = 0;
                pending.clear();
                continue;
            }
            if chunk.is_empty() {
                break;
            }
            read_any = true;
            pending.extend_from_slice(&chunk);
            if !crate::logs::emit(&mut pending, &mut offset, tx, false).await {
                return Ok(());
            }
        }
        if !follow {
            crate::logs::emit(&mut pending, &mut offset, tx, true).await;
            return Ok(());
        }
        if !read_any {
            tokio::select! {
                () = tx.closed() => return Ok(()),
                () = tokio::time::sleep(crate::logs::FOLLOW_INTERVAL) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    fn volume(dir: &Path) -> Volume {
        let meta = std::fs::metadata(dir).unwrap();
        Volume::new(dir, meta.uid(), meta.gid())
    }

    #[tokio::test]
    async fn a_directory_is_made_with_the_volumes_group_and_mode_and_never_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let v = volume(dir.path());
        let data = dir.path().join("spaces/s1/data");
        v.make_dir(&data).await.unwrap();
        for made in [
            &data,
            &dir.path().join("spaces/s1"),
            &dir.path().join("spaces"),
        ] {
            let meta = std::fs::metadata(made).unwrap();
            assert_eq!(meta.permissions().mode() & 0o7777, 0o2770, "{made:?}");
            assert_eq!((meta.uid(), meta.gid()), (v.hub_uid(), v.group()));
        }
        // Again is nothing; a path off the volume and one with `..` are
        // refused.
        v.make_dir(&data).await.unwrap();
        assert!(v.make_dir(Path::new("/tmp")).await.is_err());
        assert!(v.make_dir(&dir.path().join("spaces/../x")).await.is_err());
        assert!(!dir.path().join("x").exists());
        // A link on the way is not followed, and nothing is made behind
        // it.
        let aside = tempfile::tempdir().unwrap();
        symlink(aside.path(), dir.path().join("spaces/s2")).unwrap();
        assert!(
            v.make_dir(&dir.path().join("spaces/s2/data"))
                .await
                .is_err()
        );
        assert!(!aside.path().join("data").exists());
        // Something that is there and is not the Hub's is not taken over.
        let other = Volume::new(dir.path(), v.hub_uid() + 1, v.group());
        let error = other.make_dir(&data).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
    }

    #[tokio::test]
    async fn a_tree_is_removed_by_its_names_and_a_link_in_its_place_is_only_unlinked() {
        let dir = tempfile::tempdir().unwrap();
        let v = volume(dir.path());
        let data = dir.path().join("spaces/s1/data");
        v.make_dir(&data).await.unwrap();
        std::fs::create_dir_all(data.join("a/b")).unwrap();
        std::fs::write(data.join("a/b/file"), b"x").unwrap();
        let aside = tempfile::tempdir().unwrap();
        std::fs::write(aside.path().join("kept"), b"kept").unwrap();
        symlink(aside.path(), data.join("out")).unwrap();
        assert!(v.is_there(&data).await.unwrap());
        assert_eq!(v.remove_tree(&data).await.unwrap(), Removal::Gone);
        assert!(!data.exists());
        assert!(aside.path().join("kept").exists());
        assert_eq!(v.remove_tree(&data).await.unwrap(), Removal::Gone);
        assert!(!v.is_there(&data).await.unwrap());
        // A link in place of the tree goes; what it points to stays.
        symlink(aside.path(), &data).unwrap();
        assert_eq!(v.remove_tree(&data).await.unwrap(), Removal::Gone);
        assert!(std::fs::symlink_metadata(&data).is_err());
        assert!(aside.path().join("kept").exists());
        // A link on the way to it: nothing behind it is touched.
        std::fs::remove_dir(dir.path().join("spaces/s1")).unwrap();
        symlink(aside.path(), dir.path().join("spaces/s1")).unwrap();
        assert!(
            v.remove_tree(&dir.path().join("spaces/s1/kept"))
                .await
                .is_err()
        );
        assert!(aside.path().join("kept").exists());
    }

    #[tokio::test]
    async fn a_log_is_read_by_opening_it_again_and_a_link_in_its_place_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let v = volume(dir.path());
        let logs = dir.path().join("logs/instances/i1.log");
        v.make_dir(&logs).await.unwrap();
        // Followed before it exists, and read as it grows.
        let mut stream = v.read_log(&logs, "instance.log", 0, true);
        std::fs::write(logs.join("instance.log"), b"one\ntwo\n").unwrap();
        assert_eq!(stream.next().await.unwrap().text, "one");
        let two = stream.next().await.unwrap();
        assert_eq!((two.text.as_str(), two.next_offset), ("two", 8));
        drop(stream);
        let lines = v.read_log(&logs, "instance.log", 4, false).collect().await;
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "two");
        // The pod replaces its log with a link to a file of the Hub's:
        // nothing of that file is read.
        let secret = dir.path().join("secret");
        std::fs::write(&secret, b"another space's line\n").unwrap();
        std::fs::remove_file(logs.join("instance.log")).unwrap();
        symlink(&secret, logs.join("instance.log")).unwrap();
        let lines = v.read_log(&logs, "instance.log", 0, false).collect().await;
        assert!(lines.is_empty(), "{lines:?}");
        // And its directory with a link to another directory.
        let other = dir.path().join("logs/instances/i2.log");
        v.make_dir(&other).await.unwrap();
        std::fs::write(other.join("instance.log"), b"not yours\n").unwrap();
        std::fs::remove_file(logs.join("instance.log")).unwrap();
        std::fs::remove_dir(&logs).unwrap();
        symlink(&other, &logs).unwrap();
        let lines = v.read_log(&logs, "instance.log", 0, false).collect().await;
        assert!(lines.is_empty(), "{lines:?}");
        // A pipe in its place does not hold the reader.
        std::fs::remove_file(&logs).unwrap();
        v.make_dir(&logs).await.unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            logs.join("instance.log"),
            rustix::fs::FileType::Fifo,
            Mode::from_bits_truncate(0o600),
            0,
        )
        .unwrap();
        let lines = v.read_log(&logs, "instance.log", 0, false).collect().await;
        assert!(lines.is_empty(), "{lines:?}");
    }

    #[tokio::test]
    async fn a_directory_the_hub_did_not_make_is_removed_and_its_own_is_left() {
        if !rustix::process::geteuid().is_root() {
            eprintln!("skipped: needs root to make a directory of another user");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let v = volume(dir.path());
        let own = dir.path().join("spaces/s1/data");
        v.make_dir(&own).await.unwrap();
        // What the node makes for a pod whose directory is missing:
        // another user's, with what the pod wrote in it.
        let stray = dir.path().join("spaces/s2/data");
        v.make_dir(&dir.path().join("spaces/s2")).await.unwrap();
        std::fs::create_dir(&stray).unwrap();
        std::fs::write(stray.join("written"), b"x").unwrap();
        std::os::unix::fs::chown(&stray, Some(v.hub_uid() + 4242), None).unwrap();
        assert!(v.remove_stray(&stray).await.unwrap());
        assert!(!stray.exists());
        assert!(!v.remove_stray(&stray).await.unwrap());
        assert!(!v.remove_stray(&own).await.unwrap());
        assert!(own.is_dir());
        assert_eq!(v.writers(&own).await.unwrap(), Vec::<u32>::new());
        std::fs::write(own.join("f"), b"x").unwrap();
        std::os::unix::fs::chown(own.join("f"), Some(v.hub_uid() + 7), None).unwrap();
        assert_eq!(v.writers(&own).await.unwrap(), vec![v.hub_uid() + 7]);
    }

    /// A refusal for want of rights is known by its kind or its number,
    /// whatever its words; any other error is not one.
    #[test]
    fn a_denial_is_known_by_its_kind_and_not_by_its_words() {
        assert!(is_denied(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cannot remove `x`: anything"
        )));
        assert!(is_denied(&io::Error::from(Errno::ACCESS)));
        assert!(is_denied(&io::Error::from(Errno::PERM)));
        assert!(!is_denied(&io::Error::other(
            "cannot remove `Permission denied`: Operation not permitted"
        )));
        assert!(!is_denied(&io::Error::from(Errno::NOTEMPTY)));
    }

    /// The system's own refusal, where the host allows one: the Hub's
    /// work done by a thread that is a user without root's rights, on a
    /// tree in which another user took the group's rights away. The
    /// removal is `Denied`, the other user is named as the writer, and
    /// with the group's rights back the same removal is `Gone`.
    #[test]
    fn what_another_user_closed_is_denied_and_its_writer_is_named() {
        use rustix::fs::{Gid, Uid};
        if !rustix::process::getuid().is_root() {
            eprintln!("skipped: only root can make files of two other users");
            return;
        }
        const HUB: u32 = 61_001;
        const WRITER: u32 = 61_002;
        const GROUP: u32 = 61_000;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let own = |path: &Path, uid: u32, mode: u32| {
            rustix::fs::chown(path, Some(Uid::from_raw(uid)), Some(Gid::from_raw(GROUP))).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let base = dir.path().join("volume");
        let tree = base.join("tree");
        let held = tree.join("held");
        std::fs::create_dir_all(&held).unwrap();
        own(&base, HUB, 0o2770);
        std::fs::write(held.join("file"), b"x").unwrap();
        std::fs::write(tree.join("plain"), b"x").unwrap();
        own(&held.join("file"), WRITER, 0o600);
        own(&tree.join("plain"), HUB, 0o640);
        own(&held, WRITER, 0o700);
        own(&tree, HUB, 0o2770);
        let v = Volume::new(&base, HUB, GROUP);
        let names = names_of(&base, &tree).unwrap();
        // The ids of one thread only: the others stay root.
        let as_hub = |work: Box<dyn FnOnce() + Send>| {
            std::thread::spawn(move || {
                rustix::thread::set_thread_groups(&[]).unwrap();
                let gid = Gid::from_raw(GROUP);
                rustix::thread::set_thread_res_gid(gid, gid, gid).unwrap();
                let uid = Uid::from_raw(HUB);
                rustix::thread::set_thread_res_uid(uid, uid, uid).unwrap();
                work();
            })
            .join()
            .unwrap();
        };
        let (root, n, vol) = (base.clone(), names.clone(), v.clone());
        as_hub(Box::new(move || {
            let denied = remove_tree_now(&root, &n).unwrap();
            assert!(matches!(denied, Removal::Denied(_)), "{denied:?}");
            assert_eq!(vol.writers_now(&n).unwrap(), vec![WRITER]);
        }));
        assert!(held.join("file").exists());
        // What a maintenance pod does as the writer: the group's rights
        // back.
        own(&held, WRITER, 0o770);
        let (root, n) = (base.clone(), names);
        as_hub(Box::new(move || {
            assert_eq!(remove_tree_now(&root, &n).unwrap(), Removal::Gone);
        }));
        assert!(!tree.exists());
    }
}
