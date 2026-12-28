//! The check a run's output tree must pass before it is handed to the
//! Hub, and the hand-over itself (experiment E16 of stage 2a).
//!
//! An output tree was written by a publisher's program. It is served to
//! other people by the Hub's own process, so it may hold nothing but
//! regular files and directories.
//!
//! Nothing of the run's own tree is ever handed over. The space's user
//! is the same for every run of a space, so while one run is finished
//! another process of that user may be alive and may hold descriptors of
//! directories and files of the tree: a file it opened for writing stays
//! writable whatever its owner and mode become, and a directory it holds
//! lets it add entries while the tree is walked. So the output is
//! **copied**:
//!
//! 1.  A first walk changes nothing and refuses a tree that holds anything
//!     but regular files and directories: a link, a pipe, a socket, a
//!     device, a file with a set-user-id or set-group-id bit, a file with
//!     more than one hard link, an entry that does not belong to the run's
//!     user, a mount point, more than `MAX_DEPTH` levels, or more files or
//!     bytes than the operator allows.
//! 2.  A second walk makes a new tree beside the run's. Every directory
//!     and file of it is created by the helper, as root, in a directory
//!     the run's user cannot enter, so no process of that user ever had a
//!     descriptor of any of it and no directory of it was ever writable by
//!     that user. Each source entry is opened again and checked on the
//!     open file, owner included; a file's bytes are read from that open
//!     file, and the limits count the bytes and entries actually copied.
//!     Each new entry is then given to the Hub's user, read-only. The top
//!     comes last: a top that belongs to the Hub's user is a finished
//!     copy.
//! 3.  The run's tree is moved aside, the copy takes its name, and the
//!     run's tree is removed.
//!
//! What a process of the run's user changes in the source while it is
//! copied can change what the copy holds, never more than the limits and
//! never anything but file bytes and names: that is what the run could
//! have written anyway. After step 2 nothing it holds reaches the copy.
//!
//! The copy needs the space of the output a second time until the run's
//! tree is removed.
//!
//! Every entry is opened by its one name in its already open parent, by
//! the rules of `openseat_shim::beneath`: held first and looked at, and
//! opened only when it is a regular file or a directory of the parent's
//! mount. So no link is followed, no mount is crossed and no pipe or
//! device is opened, whatever is swapped in while the walks run.
//! `openat2`, which has flags for the same, is not used: systemd answers it
//! with ENOSYS in the helper's own unit (`RestrictSUIDSGID=yes`).

use crate::files::Owner;
use openseat_shim::beneath::{self, OpenError};
use rustix::fs::{AtFlags, Dir, FileType, Gid, Mode, OFlags, Stat, Uid};
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;

/// The deepest tree accepted.
pub const MAX_DEPTH: usize = 128;

/// The modes of a published output: nothing in it can be changed, also
/// not by the Hub's own user without changing the mode first.
pub const FILE_MODE: u32 = 0o400;
pub const DIR_MODE: u32 = 0o500;
/// The top directory can be renamed by its owner.
pub const TOP_MODE: u32 = 0o700;

/// What the operator allows an output to hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputLimits {
    pub files: u64,
    pub bytes: u64,
}

/// What a tree holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counted {
    pub files: u64,
    pub directories: u64,
    pub bytes: u64,
}

/// Why a tree was not handed over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputError {
    /// It holds something an output may not hold.
    Refused(String),
    /// It is over a limit.
    TooLarge(String),
    /// The system said no.
    Failed(String),
    /// The disk, or the quota of the user the copy is made for, is full.
    /// The tree may be fine; there is no room for its copy.
    NoSpace(String),
}

impl std::fmt::Display for OutputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OutputError::Refused(m)
            | OutputError::TooLarge(m)
            | OutputError::Failed(m)
            | OutputError::NoSpace(m) => f.write_str(m),
        }
    }
}

type Verdict<T> = Result<T, OutputError>;

fn kind(stat: &Stat) -> &'static str {
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Symlink => "a symbolic link",
        FileType::Fifo => "a named pipe",
        FileType::Socket => "a socket",
        FileType::CharacterDevice | FileType::BlockDevice => "a device",
        FileType::Directory => "a directory",
        FileType::RegularFile => "a regular file",
        _ => "of an unknown kind",
    }
}

/// A path inside the tree, for a message. Names are the publisher's:
/// control characters are escaped and a long path is cut.
fn shown(path: &[OsString]) -> String {
    let text = path
        .iter()
        .map(|p| p.to_string_lossy().escape_debug().to_string())
        .collect::<Vec<_>>()
        .join("/");
    if text.len() > 300 {
        let cut: String = text.chars().take(300).collect();
        format!("{cut}...")
    } else {
        text
    }
}

fn failed(what: &str, at: &[OsString], e: Errno) -> OutputError {
    let message = format!("cannot {what} `{}`: {e}", shown(at));
    if no_space(e) {
        OutputError::NoSpace(message)
    } else {
        OutputError::Failed(message)
    }
}

/// Whether an error says that the disk or a quota is full.
fn no_space(e: Errno) -> bool {
    e == Errno::NOSPC || e == Errno::DQUOT
}

/// What became of the run's tree under the walk.
const CHANGED: &str = "changed while the output was taken over";

/// An error from the run's own tree. The tree may change under the walk:
/// a process of the same user can still be going. An entry that is gone,
/// or is something else than it was a moment ago, is the output's fault
/// and the output is refused. Only what the tree cannot cause is a
/// failure of the helper.
fn from_tree(what: &str, at: &[OsString], e: Errno) -> OutputError {
    match e {
        Errno::NOENT
        | Errno::NOTDIR
        | Errno::LOOP
        | Errno::ISDIR
        | Errno::NXIO
        | Errno::STALE
        | Errno::ACCESS
        | Errno::PERM => refused(at, CHANGED),
        e => failed(what, at, e),
    }
}

/// As [`from_tree`], for an entry that was not opened.
fn not_opened(what: &str, at: &[OsString], e: OpenError) -> OutputError {
    match e {
        OpenError::MountPoint => refused(at, "is a mount point"),
        OpenError::Absent | OpenError::Link | OpenError::Kind(_) => refused(at, CHANGED),
        OpenError::System { errno, .. } => match errno {
            // `AGAIN`: a process of the run's user holds a lease of the
            // file, which it must give up first.
            Errno::STALE | Errno::ACCESS | Errno::PERM | Errno::AGAIN => refused(at, CHANGED),
            _ => OutputError::Failed(format!("cannot {what} `{}`: {e}", shown(at))),
        },
    }
}

/// Where a test may change the tree under the walk.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Moment {
    /// A name was read from its directory; nothing was looked at yet.
    Read,
    /// The entry was looked at and is about to be opened.
    Seen,
}

#[cfg(test)]
type Meddler = Box<dyn FnMut(Moment, &[OsString])>;

fn refused(at: &[OsString], why: impl std::fmt::Display) -> OutputError {
    OutputError::Refused(format!("`{}` {why}", shown(at)))
}

/// The name, beside an output, of the copy while it is made.
pub fn staging_name(name: &OsStr) -> OsString {
    let mut staging = name.to_os_string();
    staging.push(".handed");
    staging
}

/// The name, beside an output, of the run's own tree once the copy has
/// taken its place.
pub fn replaced_name(name: &OsStr) -> OsString {
    let mut replaced = name.to_os_string();
    replaced.push(".replaced");
    replaced
}

struct Walk {
    limits: OutputLimits,
    /// Every entry must belong to this user.
    owner: u32,
    /// The user the copy is given to. `None` for the walk that only
    /// checks.
    to: Option<Owner>,
    seen: Counted,
    #[cfg(test)]
    meddler: Option<Meddler>,
}

impl Walk {
    fn new(limits: OutputLimits, owner: u32, to: Option<Owner>) -> Self {
        Self {
            limits,
            owner,
            to,
            seen: Counted::default(),
            #[cfg(test)]
            meddler: MEDDLER.with(|slot| slot.borrow_mut().take()),
        }
    }

    #[cfg(test)]
    fn at_moment(&mut self, moment: Moment, at: &[OsString]) {
        if let Some(meddler) = &mut self.meddler {
            meddler(moment, at);
        }
    }

    fn owned(&self, stat: &Stat, at: &[OsString]) -> Verdict<()> {
        if stat.st_uid != self.owner {
            return Err(refused(
                at,
                format!("belongs to user {}, not to the run's user", stat.st_uid),
            ));
        }
        Ok(())
    }

    /// The rules for a file, without its size.
    fn file_rules(&self, stat: &Stat, at: &[OsString]) -> Verdict<()> {
        if stat.st_mode & 0o6000 != 0 {
            return Err(refused(at, "has a set-user-id or set-group-id bit"));
        }
        if stat.st_nlink != 1 {
            return Err(refused(at, "has more than one hard link"));
        }
        self.owned(stat, at)
    }

    fn within(&self) -> Verdict<()> {
        // Directories count as entries too, so that a tree of empty
        // directories cannot be as large as it likes.
        if self.seen.files + self.seen.directories > self.limits.files {
            return Err(OutputError::TooLarge(format!(
                "the output holds more than {} files and directories \
                 (`limits.output_files`)",
                self.limits.files
            )));
        }
        if self.seen.bytes > self.limits.bytes {
            return Err(OutputError::TooLarge(format!(
                "the output is larger than {} bytes (`limits.output_size`)",
                self.limits.bytes
            )));
        }
        Ok(())
    }

    /// Copies an open source file into a new file `name` of `dest`. The
    /// limit counts what is read, not what the file said its size was: a
    /// file that grows while it is read ends the copy at the limit.
    fn copy_file(
        &mut self,
        source: &OwnedFd,
        dest: BorrowedFd<'_>,
        name: &OsStr,
        to: Owner,
        at: &[OsString],
    ) -> Verdict<()> {
        // `name` is one name, read from a directory. `EXCL` makes a new
        // file or fails: no link and no mount can be behind the name.
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL;
        let target = rustix::fs::openat(
            dest,
            name,
            flags | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(|e| failed("create the copy of", at, e))?;
        let mut buffer = vec![0u8; 256 * 1024];
        loop {
            let read = match rustix::io::read(source, &mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(Errno::INTR) => continue,
                Err(e) => return Err(from_tree("read", at, e)),
            };
            self.seen.bytes = self.seen.bytes.saturating_add(read as u64);
            self.within()?;
            let mut rest = &buffer[..read];
            while !rest.is_empty() {
                #[cfg(test)]
                if let Some(e) = WRITE_FAULT.with(std::cell::Cell::take) {
                    return Err(failed("write the copy of", at, e));
                }
                match rustix::io::write(&target, rest) {
                    Ok(written) => rest = &rest[written..],
                    Err(Errno::INTR) => {}
                    Err(e) => return Err(failed("write the copy of", at, e)),
                }
            }
        }
        change(&target, to, FILE_MODE, at)
    }

    /// Walks `dir`. With `dest`, every entry is also made in it.
    fn directory(
        &mut self,
        dir: BorrowedFd<'_>,
        dest: Option<BorrowedFd<'_>>,
        at: &mut Vec<OsString>,
    ) -> Verdict<()> {
        if at.len() >= MAX_DEPTH {
            return Err(OutputError::Refused(format!(
                "the output is deeper than {MAX_DEPTH} directories"
            )));
        }
        let reader = Dir::read_from(dir).map_err(|e| from_tree("read", at, e))?;
        for entry in reader {
            let entry = entry.map_err(|e| from_tree("read", at, e))?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            let name = OsString::from_vec(name.to_vec());
            at.push(name.clone());
            #[cfg(test)]
            self.at_moment(Moment::Read, at);
            let hint = rustix::fs::statat(dir, &name, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|e| from_tree("look at", at, e))?;
            #[cfg(test)]
            self.at_moment(Moment::Seen, at);
            match FileType::from_raw_mode(hint.st_mode) {
                FileType::Directory => {
                    let child = beneath::open_dir(dir, &name)
                        .map_err(|e| not_opened("open the directory", at, e))?;
                    let stat = rustix::fs::fstat(&child).map_err(|e| failed("look at", at, e))?;
                    self.owned(&stat, at)?;
                    self.seen.directories += 1;
                    self.within()?;
                    match (dest, self.to) {
                        (Some(dest), Some(to)) => {
                            // Root's, and nobody else's, until it is full.
                            rustix::fs::mkdirat(dest, &name, Mode::from_bits_truncate(0o700))
                                .map_err(|e| failed("create the copy of", at, e))?;
                            let made = beneath::open_dir(dest, &name).map_err(|e| {
                                OutputError::Failed(format!(
                                    "cannot open the copy of `{}`: {e}",
                                    shown(at)
                                ))
                            })?;
                            self.directory(child.as_fd(), Some(made.as_fd()), at)?;
                            change(&made, to, DIR_MODE, at)?;
                        }
                        _ => self.directory(child.as_fd(), None, at)?,
                    }
                }
                FileType::RegularFile => match (dest, self.to) {
                    (Some(dest), Some(to)) => {
                        let file = beneath::open_file(dir, &name)
                            .map_err(|e| not_opened("open", at, e))?;
                        let stat =
                            rustix::fs::fstat(&file).map_err(|e| failed("look at", at, e))?;
                        // The same rules again, now on the open file.
                        self.file_rules(&stat, at)?;
                        self.seen.files += 1;
                        self.within()?;
                        self.copy_file(&file, dest, &name, to, at)?;
                    }
                    _ => {
                        self.file_rules(&hint, at)?;
                        self.seen.files += 1;
                        self.seen.bytes = self
                            .seen
                            .bytes
                            .saturating_add(u64::try_from(hint.st_size).unwrap_or(u64::MAX));
                        self.within()?;
                    }
                },
                _ => return Err(refused(at, format!("is {}", kind(&hint)))),
            }
            at.pop();
        }
        Ok(())
    }
}

fn change(file: &OwnedFd, to: Owner, mode: u32, at: &[OsString]) -> Verdict<()> {
    rustix::fs::fchown(
        file,
        Some(Uid::from_raw(to.uid)),
        Some(Gid::from_raw(to.gid)),
    )
    .map_err(|e| failed("change the owner of", at, e))?;
    rustix::fs::fchmod(file, Mode::from_bits_truncate(mode))
        .map_err(|e| failed("change the mode of", at, e))
}

fn open_top(parent: BorrowedFd<'_>, name: &OsStr) -> Verdict<(OwnedFd, Stat)> {
    let top = beneath::open_dir(parent, name).map_err(|e| match e {
        OpenError::Link | OpenError::Kind(_) => {
            OutputError::Refused("the output directory is a link or not a directory".to_owned())
        }
        OpenError::MountPoint => {
            OutputError::Refused("the output directory is a mount point".to_owned())
        }
        e => OutputError::Failed(format!("cannot open the output directory: {e}")),
    })?;
    let stat = rustix::fs::fstat(&top)
        .map_err(|e| OutputError::Failed(format!("cannot look at the output directory: {e}")))?;
    Ok((top, stat))
}

fn open_owned_top(parent: BorrowedFd<'_>, name: &OsStr, from: u32) -> Verdict<OwnedFd> {
    let (top, stat) = open_top(parent, name)?;
    if stat.st_uid != from {
        return Err(OutputError::Refused(format!(
            "the output directory belongs to user {}, not to the run's user",
            stat.st_uid
        )));
    }
    Ok(top)
}

/// Checks the tree `name` inside `parent`, which must belong to the user
/// `from`, and changes nothing. Returns what it holds.
pub fn check(parent: impl AsFd, name: &OsStr, from: u32, limits: OutputLimits) -> Verdict<Counted> {
    let top = open_owned_top(parent.as_fd(), name, from)?;
    let mut walk = Walk::new(limits, from, None);
    walk.directory(top.as_fd(), None, &mut Vec::new())?;
    Ok(walk.seen)
}

#[cfg(test)]
thread_local! {
    /// What the next walk of this thread calls at each [`Moment`].
    static MEDDLER: std::cell::RefCell<Option<Meddler>> = const { std::cell::RefCell::new(None) };
    /// The error the next write of a copy on this thread fails with, as a
    /// full disk would make it fail.
    static WRITE_FAULT: std::cell::Cell<Option<Errno>> = const { std::cell::Cell::new(None) };
}

fn system(what: &str, e: impl std::fmt::Display) -> OutputError {
    OutputError::Failed(format!("cannot {what}: {e}"))
}

/// An error of the system on the copy's own directory.
fn on_copy(what: &str, e: Errno) -> OutputError {
    if no_space(e) {
        OutputError::NoSpace(format!("cannot {what}: {e}"))
    } else {
        system(what, e)
    }
}

/// Copies the tree `name` inside `parent`, which belongs to the user
/// `from`, into a new tree with the staging name beside it, and gives the
/// copy to `to`, read-only. The source is only read. `parent` must be a
/// directory the user `from` cannot enter. Returns what was copied.
pub fn copy(
    parent: impl AsFd,
    name: &OsStr,
    from: u32,
    to: Owner,
    limits: OutputLimits,
) -> Verdict<Counted> {
    let parent = parent.as_fd();
    let staging = staging_name(name);
    // What an earlier attempt left is not continued.
    crate::files::remove_tree(parent, &staging).map_err(|e| system("remove an old copy", e))?;
    let top = open_owned_top(parent, name, from)?;
    rustix::fs::mkdirat(parent, &staging, Mode::from_bits_truncate(0o700))
        .map_err(|e| on_copy("create the copy of the output", e))?;
    let made = beneath::open_dir(parent, &staging)
        .map_err(|e| system("open the copy of the output", e))?;
    let mut walk = Walk::new(limits, from, Some(to));
    walk.directory(top.as_fd(), Some(made.as_fd()), &mut Vec::new())?;
    // Last: a top that is the Hub's is a copy that is complete.
    change(&made, to, TOP_MODE, &[])?;
    Ok(walk.seen)
}

/// Puts a finished copy where the output was: the run's own tree gets
/// the replaced name, the copy gets `name`.
pub fn put_in_place(parent: impl AsFd, name: &OsStr) -> Verdict<()> {
    let parent = parent.as_fd();
    let replaced = replaced_name(name);
    crate::files::remove_tree(parent, &replaced).map_err(|e| system("remove an old output", e))?;
    match rustix::fs::renameat(parent, name, parent, &replaced) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(e) => return Err(system("move the run's output aside", e)),
    }
    rustix::fs::renameat(parent, staging_name(name), parent, name)
        .map_err(|e| system("put the copy of the output in its place", e))
}

/// Whether a finished copy waits beside a missing or replaced output: a
/// staging tree whose top belongs to `to`. An earlier call was cut off
/// after the copy was complete. That it cannot be looked at is an error, not
/// a "no": it may be all there is of the output.
pub fn finished_copy_waits(parent: impl AsFd, name: &OsStr, to: Owner) -> Verdict<bool> {
    match rustix::fs::statat(parent, staging_name(name), AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => {
            Ok(stat.st_uid == to.uid
                && FileType::from_raw_mode(stat.st_mode) == FileType::Directory)
        }
        Err(Errno::NOENT) => Ok(false),
        Err(e) => Err(system("look at the copy of the output", e)),
    }
}

/// Checks the tree `name` inside `parent` and, if it passes, replaces it
/// with a copy that belongs to `to` and is read-only. A tree that is
/// refused is unchanged; the caller removes it, and whatever has the
/// staging or the replaced name.
///
/// The run's own tree is left under the replaced name for the caller to
/// remove: that can take long, and nothing depends on it.
pub fn hand_over(
    parent: impl AsFd,
    name: &OsStr,
    from: u32,
    to: Owner,
    limits: OutputLimits,
) -> Verdict<Counted> {
    let parent = parent.as_fd();
    check(parent, name, from, limits)?;
    let counted = copy(parent, name, from, to, limits)?;
    put_in_place(parent, name)?;
    Ok(counted)
}

#[cfg(test)]
#[path = "../../openseat-shim/tests/support/no_openat2.rs"]
mod no_openat2;

#[cfg(test)]
mod tests {
    use super::no_openat2::without_openat2;
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
    use std::path::Path;

    const LIMITS: OutputLimits = OutputLimits {
        files: 1000,
        bytes: 1_000_000,
    };

    fn me() -> Owner {
        Owner {
            uid: rustix::process::getuid().as_raw(),
            gid: rustix::process::getgid().as_raw(),
        }
    }

    struct Tree {
        _tmp: tempfile::TempDir,
        parent: OwnedFd,
        top: std::path::PathBuf,
    }

    fn tree() -> Tree {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join("output");
        std::fs::create_dir(&top).unwrap();
        std::fs::write(top.join("index.html"), "<p>hello</p>").unwrap();
        std::fs::create_dir(top.join("site_libs")).unwrap();
        std::fs::write(top.join("site_libs/a.js"), "1;").unwrap();
        let parent = crate::files::open_root(tmp.path()).unwrap();
        Tree {
            _tmp: tmp,
            parent,
            top,
        }
    }

    fn run(tree: &Tree) -> Verdict<Counted> {
        hand_over(&tree.parent, OsStr::new("output"), me().uid, me(), LIMITS)
    }

    /// The helper's own unit has `RestrictSUIDSGID=yes`, under which
    /// systemd answers `openat2` with ENOSYS.
    #[test]
    fn an_output_is_handed_over_where_the_system_has_no_openat2() {
        let tree = tree();
        let counted = without_openat2(|| run(&tree)).unwrap();
        assert_eq!((counted.files, counted.directories), (2, 1));
        assert_eq!(mode(&tree.top), TOP_MODE);
        assert_eq!(mode(&tree.top.join("site_libs/a.js")), FILE_MODE);
        assert_eq!(
            std::fs::read_to_string(tree.top.join("site_libs/a.js")).unwrap(),
            "1;"
        );
    }

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    #[test]
    fn a_plain_tree_is_handed_over_read_only() {
        let tree = tree();
        std::fs::set_permissions(
            tree.top.join("index.html"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        let counted = run(&tree).unwrap();
        assert_eq!(
            counted,
            Counted {
                files: 2,
                directories: 1,
                bytes: 14
            }
        );
        assert_eq!(mode(&tree.top), TOP_MODE);
        assert_eq!(mode(&tree.top.join("index.html")), FILE_MODE);
        assert_eq!(mode(&tree.top.join("site_libs")), DIR_MODE);
        assert_eq!(mode(&tree.top.join("site_libs/a.js")), FILE_MODE);
    }

    #[test]
    fn a_refused_tree_is_not_changed() {
        type Plant = Box<dyn Fn(&Path)>;
        let cases: Vec<(&str, Plant)> = vec![
            (
                "a symbolic link",
                Box::new(|top| symlink("/etc/passwd", top.join("site_libs/passwd")).unwrap()),
            ),
            (
                "a symbolic link",
                Box::new(|top| symlink("/", top.join("root")).unwrap()),
            ),
            (
                "a symbolic link",
                Box::new(|top| symlink("nowhere", top.join("dangling")).unwrap()),
            ),
            (
                "a named pipe",
                Box::new(|top| {
                    rustix::fs::mknodat(
                        rustix::fs::CWD,
                        top.join("pipe"),
                        FileType::Fifo,
                        Mode::from_bits_truncate(0o644),
                        0,
                    )
                    .unwrap();
                }),
            ),
            (
                "a socket",
                Box::new(|top| {
                    std::os::unix::net::UnixListener::bind(top.join("sock")).unwrap();
                }),
            ),
            (
                "set-user-id",
                Box::new(|top| {
                    std::fs::set_permissions(
                        top.join("site_libs/a.js"),
                        std::fs::Permissions::from_mode(0o4755),
                    )
                    .unwrap();
                }),
            ),
            (
                "set-user-id or set-group-id",
                Box::new(|top| {
                    std::fs::set_permissions(
                        top.join("index.html"),
                        std::fs::Permissions::from_mode(0o2644),
                    )
                    .unwrap();
                }),
            ),
            (
                "hard link",
                Box::new(|top| {
                    std::fs::hard_link(top.join("index.html"), top.join("again.html")).unwrap();
                }),
            ),
            (
                "hard link",
                Box::new(|top| {
                    // A link to a file outside the tree.
                    let outside = top.parent().unwrap().join("outside");
                    std::fs::write(&outside, "x").unwrap();
                    std::fs::hard_link(&outside, top.join("inside")).unwrap();
                }),
            ),
            (
                "deeper than",
                Box::new(|top| {
                    let mut dir = top.to_path_buf();
                    let mut fd = crate::files::open_root(top).unwrap();
                    for _ in 0..(MAX_DEPTH + 2) {
                        dir.push("d");
                        rustix::fs::mkdirat(&fd, "d", Mode::from_bits_truncate(0o700)).unwrap();
                        fd = rustix::fs::openat(
                            &fd,
                            "d",
                            OFlags::RDONLY | OFlags::DIRECTORY,
                            Mode::empty(),
                        )
                        .unwrap();
                    }
                }),
            ),
        ];
        for (n, (word, change)) in cases.iter().enumerate() {
            let tree = tree();
            change(&tree.top);
            let before = mode(&tree.top.join("index.html"));
            let error = run(&tree).unwrap_err();
            assert!(
                matches!(&error, OutputError::Refused(m) if m.contains(word)),
                "case {n}: {error:?}"
            );
            // The first pass refused: nothing was changed.
            assert_eq!(mode(&tree.top.join("index.html")), before, "case {n}");
            assert_ne!(mode(&tree.top), TOP_MODE, "case {n}");
            // A deep tree must be removable by the tests' own clean-up.
            let _ = crate::files::remove_tree(&tree.parent, OsStr::new("output"));
        }
    }

    #[test]
    fn a_device_is_refused() {
        if !rustix::process::getuid().is_root() {
            eprintln!("skipped: making a device node needs root");
            return;
        }
        let tree = tree();
        let made = rustix::fs::mknodat(
            rustix::fs::CWD,
            tree.top.join("null"),
            FileType::CharacterDevice,
            Mode::from_bits_truncate(0o666),
            rustix::fs::makedev(1, 3),
        );
        if made.is_err() {
            eprintln!("skipped: this host does not let root make a device node");
            return;
        }
        let error = run(&tree).unwrap_err();
        assert!(matches!(&error, OutputError::Refused(m) if m.contains("a device")));
    }

    #[test]
    fn an_entry_of_another_user_is_refused() {
        let tree = tree();
        // The tree is the test's own; a run's user with another id owns
        // nothing in it.
        let other = me().uid + 1;
        let error = hand_over(&tree.parent, OsStr::new("output"), other, me(), LIMITS).unwrap_err();
        assert!(matches!(&error, OutputError::Refused(m) if m.contains("belongs to user")));
        if rustix::process::getuid().is_root() {
            // One file of another user inside a tree of the run's user.
            std::os::unix::fs::chown(tree.top.join("site_libs/a.js"), Some(4242), None).unwrap();
            let error = run(&tree).unwrap_err();
            assert!(
                matches!(&error, OutputError::Refused(m) if m.contains("site_libs/a.js")),
                "{error:?}"
            );
        }
    }

    #[test]
    fn a_tree_over_a_limit_is_too_large() {
        let tree = tree();
        let few = OutputLimits {
            files: 2,
            bytes: 1_000_000,
        };
        let error = hand_over(&tree.parent, OsStr::new("output"), me().uid, me(), few).unwrap_err();
        assert!(matches!(&error, OutputError::TooLarge(m) if m.contains("output_files")));
        let small = OutputLimits {
            files: 100,
            bytes: 13,
        };
        let error =
            hand_over(&tree.parent, OsStr::new("output"), me().uid, me(), small).unwrap_err();
        assert!(matches!(&error, OutputError::TooLarge(m) if m.contains("output_size")));
        // A sparse file counts by its length, not by the blocks it uses.
        let file = std::fs::File::create(tree.top.join("sparse")).unwrap();
        file.set_len(2_000_000).unwrap();
        let error = run(&tree).unwrap_err();
        assert!(matches!(&error, OutputError::TooLarge(_)));
        assert_ne!(mode(&tree.top), TOP_MODE);
    }

    #[test]
    fn the_top_directory_itself_may_not_be_a_link() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("real")).unwrap();
        symlink("real", tmp.path().join("output")).unwrap();
        let parent = crate::files::open_root(tmp.path()).unwrap();
        let error = hand_over(&parent, OsStr::new("output"), me().uid, me(), LIMITS).unwrap_err();
        assert!(matches!(error, OutputError::Refused(_)), "{error:?}");
        let error = hand_over(&parent, OsStr::new("../x"), me().uid, me(), LIMITS).unwrap_err();
        assert!(!matches!(error, OutputError::TooLarge(_)));
    }

    #[test]
    fn a_name_with_control_characters_is_escaped_in_the_message() {
        let tree = tree();
        symlink("x", tree.top.join("a\nb\u{1b}[31m")).unwrap();
        let error = run(&tree).unwrap_err().to_string();
        assert!(
            !error.contains('\n') && !error.contains('\u{1b}'),
            "{error}"
        );
    }

    #[test]
    fn what_was_open_in_the_runs_tree_cannot_change_the_tree_handed_over() {
        use std::io::Write;
        let tree = tree();
        let before = std::fs::metadata(tree.top.join("index.html"))
            .unwrap()
            .ino();
        // Held from before the hand-over, as a second run of the same
        // space could hold them.
        let top = crate::files::open_root(&tree.top).unwrap();
        let below = crate::files::open_root(&tree.top.join("site_libs")).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(tree.top.join("index.html"))
            .unwrap();
        run(&tree).unwrap();

        // Every one of these works: the old tree is still the run's.
        file.write_all(&vec![b'x'; 3_000_000]).unwrap();
        for dir in [&top, &below] {
            rustix::fs::mkdirat(dir, "made", Mode::from_bits_truncate(0o777)).unwrap();
            rustix::fs::symlinkat("/etc/passwd", dir, "link").unwrap();
        }

        // None of it is in the tree that was handed over: that tree is
        // made of other files and other directories.
        let handed = std::fs::metadata(tree.top.join("index.html")).unwrap();
        assert_ne!(handed.ino(), before);
        assert_eq!(
            std::fs::read_to_string(tree.top.join("index.html")).unwrap(),
            "<p>hello</p>"
        );
        let mut names: Vec<_> = walkdir(&tree.top);
        names.sort();
        assert_eq!(names, ["index.html", "site_libs", "site_libs/a.js"]);
        assert_eq!(mode(&tree.top), TOP_MODE);
        assert_eq!(mode(&tree.top.join("site_libs")), DIR_MODE);
        // The run's own tree waits under the other name for its removal.
        let old = tree.top.with_file_name("output.replaced");
        assert!(old.join("made").is_dir());
        assert_eq!(
            std::fs::metadata(old.join("index.html")).unwrap().ino(),
            before
        );
    }

    fn walkdir(top: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut todo = vec![top.to_path_buf()];
        while let Some(dir) = todo.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                found.push(path.strip_prefix(top).unwrap().to_str().unwrap().to_owned());
                if std::fs::symlink_metadata(&path).unwrap().is_dir() {
                    todo.push(path);
                }
            }
        }
        found
    }

    #[test]
    fn the_limits_hold_for_what_is_copied_not_for_what_was_measured() {
        // The copy counts again, by the bytes it reads: a tree that grew
        // after it was checked is stopped at the limit.
        let tree = tree();
        check(&tree.parent, OsStr::new("output"), me().uid, LIMITS).unwrap();
        std::fs::write(tree.top.join("grown"), vec![b'x'; 600_000]).unwrap();
        std::fs::write(tree.top.join("site_libs/grown"), vec![b'x'; 600_000]).unwrap();
        let error = copy(&tree.parent, OsStr::new("output"), me().uid, me(), LIMITS).unwrap_err();
        assert!(
            matches!(&error, OutputError::TooLarge(m) if m.contains("output_size")),
            "{error}"
        );
        // The source is as it was, and the unfinished copy does not count
        // as one.
        assert!(tree.top.join("index.html").exists());
        assert_ne!(mode(&tree.top), TOP_MODE);
        let few = OutputLimits {
            files: 3,
            bytes: 10_000_000,
        };
        let error = copy(&tree.parent, OsStr::new("output"), me().uid, me(), few).unwrap_err();
        assert!(
            matches!(&error, OutputError::TooLarge(m) if m.contains("output_files")),
            "{error}"
        );
    }

    #[test]
    fn what_an_earlier_attempt_left_is_not_part_of_the_copy() {
        let tree = tree();
        let stale = tree.top.with_file_name("output.handed");
        std::fs::create_dir(&stale).unwrap();
        std::fs::write(stale.join("stale.txt"), "old").unwrap();
        run(&tree).unwrap();
        assert!(!tree.top.join("stale.txt").exists());
        assert!(!stale.exists());
        let mut names = walkdir(&tree.top);
        names.sort();
        assert_eq!(names, ["index.html", "site_libs", "site_libs/a.js"]);
    }

    #[test]
    fn a_finished_copy_is_put_in_place_later() {
        let tree = tree();
        let name = OsStr::new("output");
        // Nothing waits before a copy was made.
        assert!(!finished_copy_waits(&tree.parent, name, me()).unwrap());
        copy(&tree.parent, name, me().uid, me(), LIMITS).unwrap();
        assert!(finished_copy_waits(&tree.parent, name, me()).unwrap());
        // Not to be able to look is no "no".
        let no_directory = std::fs::File::open("/dev/null");
        assert!(finished_copy_waits(no_directory.unwrap(), name, me()).is_err());
        put_in_place(&tree.parent, name).unwrap();
        assert!(!finished_copy_waits(&tree.parent, name, me()).unwrap());
        assert_eq!(mode(&tree.top), TOP_MODE);
        assert_eq!(mode(&tree.top.join("site_libs/a.js")), FILE_MODE);
        // Once more, with the run's tree already gone.
        std::fs::rename(&tree.top, tree.top.with_file_name("output.handed")).unwrap();
        put_in_place(&tree.parent, name).unwrap();
        assert_eq!(mode(&tree.top), TOP_MODE);
    }

    #[test]
    fn a_full_disk_or_quota_while_copying_is_told_apart_from_other_failures() {
        for errno in [Errno::NOSPC, Errno::DQUOT] {
            let tree = tree();
            WRITE_FAULT.with(|fault| fault.set(Some(errno)));
            let error = run(&tree).unwrap_err();
            assert!(
                matches!(&error, OutputError::NoSpace(m) if m.contains("cannot write the copy of")),
                "{error:?}"
            );
            // The run's tree is where it was, and is still the run's: the
            // caller removes it with the unfinished copy beside it.
            assert_eq!(walkdir(&tree.top).len(), 3);
            assert_eq!(mode(&tree.top.join("index.html")) & 0o600, 0o600);
        }
        // Any other error of a write stays a failure of the helper.
        let tree = tree();
        WRITE_FAULT.with(|fault| fault.set(Some(Errno::IO)));
        let error = run(&tree).unwrap_err();
        assert!(matches!(error, OutputError::Failed(_)), "{error:?}");
        // The fault is used once: the next hand-over works.
        run(&tree).unwrap();
        assert_eq!(mode(&tree.top), TOP_MODE);
    }

    /// The run's user puts a pipe where a file was looked at: it is not
    /// opened, so nothing waits, and the output is refused.
    #[test]
    fn a_pipe_swapped_in_for_a_file_is_refused_without_waiting() {
        let held = tree();
        let top = held.top.clone();
        meddle(Moment::Seen, "index.html", move || {
            std::fs::remove_file(top.join("index.html")).unwrap();
            rustix::fs::mknodat(
                rustix::fs::CWD,
                top.join("index.html"),
                FileType::Fifo,
                Mode::from_bits_truncate(0o666),
                0,
            )
            .unwrap();
        });
        let copied = copy(&held.parent, OsStr::new("output"), me().uid, me(), LIMITS);
        assert_changed(copied, "a pipe");
    }

    struct Mounted(std::path::PathBuf);

    impl Drop for Mounted {
        fn drop(&mut self) {
            let mut umount = std::process::Command::new("umount");
            let _ = umount.arg("-l").arg(&self.0).status();
        }
    }

    #[test]
    fn a_mount_in_the_tree_is_refused_also_one_of_the_same_file_system() {
        if !rustix::process::getuid().is_root() {
            eprintln!("skipped: a bind mount needs root");
            return;
        }
        for at in ["site_libs", "index.html"] {
            let tree = tree();
            let outside = tree.top.with_file_name("outside");
            std::fs::create_dir(&outside).unwrap();
            std::fs::write(outside.join("canary"), "canary").unwrap();
            let (from, to) = match at {
                "site_libs" => (outside.clone(), tree.top.join(at)),
                _ => (outside.join("canary"), tree.top.join(at)),
            };
            let mut mount = std::process::Command::new("mount");
            let status = mount.arg("--bind").args([&from, &to]).status().unwrap();
            assert!(status.success());
            let _mounted = Mounted(to);
            let error = run(&tree).unwrap_err();
            assert!(
                matches!(&error, OutputError::Refused(m) if m.contains("is a mount point")),
                "{at}: {error:?}"
            );
        }
        // The output itself.
        let tree = tree();
        let mut mount = std::process::Command::new("mount");
        let status = mount.arg("--bind").args([&tree.top; 2]).status().unwrap();
        assert!(status.success());
        let _mounted = Mounted(tree.top.clone());
        let error = run(&tree).unwrap_err();
        assert!(
            matches!(&error, OutputError::Refused(m) if m.contains("is a mount point")),
            "{error:?}"
        );
    }

    /// What the tree cannot cause is the helper's failure, which the Hub
    /// logs and tries again; what it can cause refuses the output.
    #[test]
    fn an_opening_the_system_refuses_is_not_the_outputs_fault() {
        let at = [OsString::from("a")];
        let system = |errno| OpenError::System {
            what: "open",
            errno,
        };
        for errno in [
            Errno::NOSYS,
            Errno::MFILE,
            Errno::NFILE,
            Errno::IO,
            Errno::NOENT,
        ] {
            let error = not_opened("open", &at, system(errno));
            assert!(
                matches!(&error, OutputError::Failed(m) if m.contains("cannot open `a`")),
                "{error:?}"
            );
        }
        for errno in [Errno::AGAIN, Errno::ACCESS, Errno::STALE] {
            let error = not_opened("open", &at, system(errno));
            assert!(matches!(&error, OutputError::Refused(_)), "{error:?}");
        }
    }

    /// Runs `change` once, at `moment` of the entry `entry`, in the next
    /// walk of this thread.
    fn meddle(moment: Moment, entry: &'static str, change: impl FnOnce() + 'static) {
        let mut change = Some(change);
        MEDDLER.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |now, at| {
                if now == moment
                    && shown(at) == entry
                    && let Some(change) = change.take()
                {
                    change();
                }
            }));
        });
    }

    fn assert_changed(result: Verdict<Counted>, what: &str) {
        let error = result.expect_err(what);
        assert!(
            matches!(&error, OutputError::Refused(m) if m.contains(CHANGED)),
            "{what}: {error}"
        );
    }

    /// A process of the run's user can still change the tree while the
    /// helper walks it. Whatever it does, at whichever moment, the output
    /// is refused; it is never a failure of the helper, and nothing of it
    /// is put in place.
    #[test]
    fn a_tree_that_changes_under_the_walk_is_refused_in_both_passes() {
        type Change = fn(&Path);
        let gone_file: Change = |top| std::fs::remove_file(top.join("index.html")).unwrap();
        let gone_dir: Change = |top| std::fs::remove_dir_all(top.join("site_libs")).unwrap();
        let file_to_dir: Change = |top| {
            std::fs::remove_file(top.join("index.html")).unwrap();
            std::fs::create_dir(top.join("index.html")).unwrap();
        };
        let file_to_link: Change = |top| {
            std::fs::remove_file(top.join("index.html")).unwrap();
            symlink("/etc/passwd", top.join("index.html")).unwrap();
        };
        let dir_to_file: Change = |top| {
            std::fs::remove_dir_all(top.join("site_libs")).unwrap();
            std::fs::write(top.join("site_libs"), "x").unwrap();
        };
        let dir_to_link: Change = |top| {
            std::fs::remove_dir_all(top.join("site_libs")).unwrap();
            symlink("/etc", top.join("site_libs")).unwrap();
        };
        let cases: [(&str, Moment, &'static str, Change); 8] = [
            (
                "a file gone before it is looked at",
                Moment::Read,
                "index.html",
                gone_file,
            ),
            (
                "a file gone before it is opened",
                Moment::Seen,
                "index.html",
                gone_file,
            ),
            (
                "a directory gone before it is looked at",
                Moment::Read,
                "site_libs",
                gone_dir,
            ),
            (
                "a directory gone before it is opened",
                Moment::Seen,
                "site_libs",
                gone_dir,
            ),
            (
                "a file that becomes a directory",
                Moment::Seen,
                "index.html",
                file_to_dir,
            ),
            (
                "a file that becomes a link",
                Moment::Seen,
                "index.html",
                file_to_link,
            ),
            (
                "a directory that becomes a file",
                Moment::Seen,
                "site_libs",
                dir_to_file,
            ),
            (
                "a directory that becomes a link",
                Moment::Seen,
                "site_libs",
                dir_to_link,
            ),
        ];
        let name = OsStr::new("output");
        for (what, moment, entry, change) in cases {
            // In the pass that copies.
            let held = tree();
            let top = held.top.clone();
            meddle(moment, entry, move || change(&top));
            assert_changed(copy(&held.parent, name, me().uid, me(), LIMITS), what);
            // Nothing took the output's place.
            assert!(
                !held.top.with_file_name("output.replaced").exists(),
                "{what}"
            );

            // In the pass that only checks. There a file is not opened:
            // one that goes after it was looked at is found by the copy.
            if moment == Moment::Seen && entry == "index.html" {
                continue;
            }
            let held = tree();
            let top = held.top.clone();
            meddle(moment, entry, move || change(&top));
            assert_changed(check(&held.parent, name, me().uid, LIMITS), what);
            // And through the whole hand-over, where the check is first.
            let held = tree();
            let top = held.top.clone();
            meddle(moment, entry, move || change(&top));
            assert_changed(run(&held), what);
            assert_ne!(mode(&held.top), TOP_MODE, "{what}");
        }
    }

    #[test]
    fn an_entry_that_comes_and_goes_under_the_walk_is_a_refusal_not_a_failure() {
        // As the process in the host test does: a directory is made and
        // removed again while its parent is read.
        let tree = tree();
        std::fs::create_dir(tree.top.join("made")).unwrap();
        let top = tree.top.clone();
        meddle(Moment::Read, "made", move || {
            std::fs::remove_dir(top.join("made")).unwrap();
        });
        assert_changed(run(&tree), "a directory made and removed");
        // The same tree, left alone, is handed over.
        run(&tree).unwrap();
    }
}
