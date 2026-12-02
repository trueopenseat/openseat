//! The check a run's output tree must pass before it is handed to the
//! Hub, and the hand-over itself (experiment E16 of stage 2a).
//!
//! An output tree was written by a publisher's program. It is served to
//! other people by the Hub's own process, so it may hold nothing but
//! regular files and directories.
//!
//! The walk is made twice. The first pass changes nothing and refuses a
//! tree that holds anything else: a link, a pipe, a socket, a device, a
//! file with a set-user-id or set-group-id bit, a file with more than one
//! hard link, an entry that does not belong to the run's user, a mount
//! point, more than `MAX_DEPTH` levels, or more files or bytes than the
//! operator allows. Only a tree that passed is touched: the second pass
//! opens every entry again, looks at what it opened, and changes owner
//! and mode on that same open file.
//!
//! Every directory is opened relative to its already open parent with
//! `openat2` and `RESOLVE_BENEATH | NO_SYMLINKS | NO_MAGICLINKS | NO_XDEV`,
//! so no link is followed and no mount is crossed, whatever is swapped in
//! between the two passes. The run's unit has ended before this is called
//! and no process of it is left; the second pass still trusts nothing the
//! first one saw.

use crate::files::Owner;
use rustix::fs::{AtFlags, Dir, FileType, Gid, Mode, OFlags, ResolveFlags, Stat, Uid};
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStringExt;

/// The deepest tree accepted.
pub const MAX_DEPTH: usize = 128;

const RESOLVE: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_MAGICLINKS)
    .union(ResolveFlags::NO_XDEV);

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
}

impl std::fmt::Display for OutputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OutputError::Refused(m) | OutputError::TooLarge(m) | OutputError::Failed(m) => {
                f.write_str(m)
            }
        }
    }
}

type Verdict<T> = Result<T, OutputError>;

#[derive(Clone, Copy)]
enum Pass {
    /// Changes nothing. Every entry must belong to this user.
    Check {
        owner: u32,
    },
    HandOver {
        to: Owner,
    },
}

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

fn open_in(dir: BorrowedFd<'_>, name: &OsStr, flags: OFlags) -> rustix::io::Result<OwnedFd> {
    rustix::fs::openat2(
        dir,
        name,
        flags | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
        RESOLVE,
    )
}

fn failed(what: &str, at: &[OsString], e: Errno) -> OutputError {
    OutputError::Failed(format!("cannot {what} `{}`: {e}", shown(at)))
}

fn refused(at: &[OsString], why: impl std::fmt::Display) -> OutputError {
    OutputError::Refused(format!("`{}` {why}", shown(at)))
}

struct Walk {
    limits: OutputLimits,
    pass: Pass,
    seen: Counted,
}

impl Walk {
    fn owned(&self, stat: &Stat, at: &[OsString]) -> Verdict<()> {
        if let Pass::Check { owner } = self.pass
            && stat.st_uid != owner
        {
            return Err(refused(
                at,
                format!("belongs to user {}, not to the run's user", stat.st_uid),
            ));
        }
        Ok(())
    }

    fn file(&mut self, stat: &Stat, at: &[OsString]) -> Verdict<()> {
        if stat.st_mode & 0o6000 != 0 {
            return Err(refused(at, "has a set-user-id or set-group-id bit"));
        }
        if stat.st_nlink != 1 {
            return Err(refused(at, "has more than one hard link"));
        }
        self.owned(stat, at)?;
        self.seen.files += 1;
        self.seen.bytes = self
            .seen
            .bytes
            .saturating_add(u64::try_from(stat.st_size).unwrap_or(u64::MAX));
        self.within()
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

    fn directory(&mut self, dir: BorrowedFd<'_>, at: &mut Vec<OsString>) -> Verdict<()> {
        if at.len() >= MAX_DEPTH {
            return Err(OutputError::Refused(format!(
                "the output is deeper than {MAX_DEPTH} directories"
            )));
        }
        let reader = Dir::read_from(dir).map_err(|e| failed("read", at, e))?;
        for entry in reader {
            let entry = entry.map_err(|e| failed("read", at, e))?;
            let name = entry.file_name().to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            let name = OsString::from_vec(name.to_vec());
            at.push(name.clone());
            let hint = rustix::fs::statat(dir, &name, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|e| failed("look at", at, e))?;
            match FileType::from_raw_mode(hint.st_mode) {
                FileType::Directory => {
                    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NONBLOCK;
                    let child = open_in(dir, &name, flags).map_err(|e| match e {
                        Errno::XDEV => refused(at, "is a mount point"),
                        Errno::LOOP | Errno::NOTDIR => {
                            refused(at, "was swapped for something else")
                        }
                        e => failed("open the directory", at, e),
                    })?;
                    let stat = rustix::fs::fstat(&child).map_err(|e| failed("look at", at, e))?;
                    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
                        return Err(refused(at, "was swapped for something else"));
                    }
                    self.owned(&stat, at)?;
                    self.seen.directories += 1;
                    self.within()?;
                    self.directory(child.as_fd(), at)?;
                    if let Pass::HandOver { to } = self.pass {
                        change(&child, to, DIR_MODE, at)?;
                    }
                }
                FileType::RegularFile => match self.pass {
                    Pass::Check { .. } => self.file(&hint, at)?,
                    Pass::HandOver { to } => {
                        // `NONBLOCK`, so that a pipe swapped in cannot
                        // hold the helper.
                        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY;
                        let file = open_in(dir, &name, flags).map_err(|e| match e {
                            Errno::LOOP | Errno::XDEV => {
                                refused(at, "was swapped for something else")
                            }
                            e => failed("open", at, e),
                        })?;
                        let stat =
                            rustix::fs::fstat(&file).map_err(|e| failed("look at", at, e))?;
                        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                            return Err(refused(at, "was swapped for something else"));
                        }
                        // The same rules again, now on the open file.
                        self.file(&stat, at)?;
                        change(&file, to, FILE_MODE, at)?;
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

fn pass(top: BorrowedFd<'_>, pass: Pass, limits: OutputLimits) -> Verdict<Counted> {
    let mut walk = Walk {
        limits,
        pass,
        seen: Counted::default(),
    };
    let mut at = Vec::new();
    walk.directory(top, &mut at)?;
    Ok(walk.seen)
}

fn open_top(parent: BorrowedFd<'_>, name: &OsStr) -> Verdict<(OwnedFd, Stat)> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NONBLOCK;
    let top = open_in(parent, name, flags).map_err(|e| match e {
        Errno::LOOP | Errno::NOTDIR => {
            OutputError::Refused("the output directory is a link or not a directory".to_owned())
        }
        Errno::XDEV => OutputError::Refused("the output directory is a mount point".to_owned()),
        e => OutputError::Failed(format!("cannot open the output directory: {e}")),
    })?;
    let stat = rustix::fs::fstat(&top)
        .map_err(|e| OutputError::Failed(format!("cannot look at the output directory: {e}")))?;
    Ok((top, stat))
}

/// Checks the tree `name` inside `parent`, which must belong to the user
/// `from`, and changes nothing. Returns what it holds.
pub fn check(parent: impl AsFd, name: &OsStr, from: u32, limits: OutputLimits) -> Verdict<Counted> {
    let (top, stat) = open_top(parent.as_fd(), name)?;
    if stat.st_uid != from {
        return Err(OutputError::Refused(format!(
            "the output directory belongs to user {}, not to the run's user",
            stat.st_uid
        )));
    }
    pass(top.as_fd(), Pass::Check { owner: from }, limits)
}

/// Checks the tree `name` inside `parent` and, if it passes, gives it to
/// `to`, read-only. A tree that is refused in the first pass is unchanged;
/// one that is refused in the second may be partly changed. Either way
/// the caller removes it.
pub fn hand_over(
    parent: impl AsFd,
    name: &OsStr,
    from: u32,
    to: Owner,
    limits: OutputLimits,
) -> Verdict<Counted> {
    let parent = parent.as_fd();
    check(parent, name, from, limits)?;
    let (top, _) = open_top(parent, name)?;
    let counted = pass(top.as_fd(), Pass::HandOver { to }, limits)?;
    change(&top, to, TOP_MODE, &[])?;
    Ok(counted)
}

#[cfg(test)]
mod tests {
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
}
