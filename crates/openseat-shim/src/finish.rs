//! The finishing checks of stages 1 and 2a, done by the agent (stage 6,
//! C30).
//!
//! **Finishing starts only after the cluster reports the application's
//! container as terminated** (C31): no process of that container can write
//! any more, and no other pod mounts the directory. The Hub then sends
//! `finish` with what is finished and the limits, and the agent calls
//! [`finish`] here, which never follows a link:
//!
//! *   [`What::Environment`] (stage 1, an environment a build wrote): the
//!     tree is checked by the tree rules and the limits, and made the
//!     caller's own and read-only, as the `podman` kind's maintenance
//!     container does (`shim maint finish-build`).
//! *   [`What::Run`] (stage 2a, a run's output directory): the tree is
//!     checked by the same rules (no device, pipe or socket, no set-id
//!     file, no hard link, no mount point, no name with a control
//!     character, and the limits of size, entries and depth), and its
//!     regular files are listed with their sizes. The Hub opens the parent
//!     first (S5 C69), reads under the no-follow rule, and a size that
//!     differs from the list is looked at again for a bounded time and then
//!     fails the finishing.
//!
//! A refusal says why, naming the entry, and what it is ([`code`]): the
//! content, a limit, a fault of reading or writing, or a full disk, told by
//! the typed kind and never by the words (C139(4)). If the agent dies
//! before it answers, the Hub does the checks in a maintenance pod that
//! mounts only that run's directories.

use crate::walk::{self, FileEntry};
use crate::{Limits, Refusal, RefusalKind, Summary};
use rustix::fs::{AtFlags, Mode, OFlags};
use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};

/// What is finished (`what` of the message `finish`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    /// An environment a build wrote (stage 1).
    Environment,
    /// A run's output (stage 2a).
    Run,
}

impl What {
    /// Reads the word of the message: `environment` or `run`.
    pub fn parse(word: &str) -> Option<What> {
        match word {
            "environment" => Some(What::Environment),
            "run" => Some(What::Run),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            What::Environment => "environment",
            What::Run => "run",
        }
    }
}

/// What a finished tree held.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Done {
    pub summary: Summary,
    /// The regular files with their sizes, for a run; empty for an
    /// environment.
    pub files: Vec<FileEntry>,
}

/// Finishes the tree whose top is open as `tree`.
pub fn finish(tree: BorrowedFd<'_>, what: What, limits: Limits) -> Result<Done, Refusal> {
    match what {
        What::Run => {
            let (summary, files) = walk::list_files(tree, limits)?;
            Ok(Done { summary, files })
        }
        What::Environment => {
            let summary = walk::check(tree, limits)?;
            walk::make_read_only(tree).map_err(|e| {
                let kind = e
                    .raw_os_error()
                    .map(rustix::io::Errno::from_raw_os_error)
                    .map_or(RefusalKind::Io, RefusalKind::of_make);
                Refusal::new("", format!("the environment cannot be made read-only: {e}")).of(kind)
            })?;
            Ok(Done {
                summary,
                files: Vec::new(),
            })
        }
    }
}

/// Finishes the tree `name` in `parent`, opening it without following a
/// link. A finished environment that is refused is removed, as a failed
/// build's is (C138(2)): what it held is not an environment. A run's
/// output is never removed here: the Hub decides what happens to it.
pub fn finish_in(
    parent: BorrowedFd<'_>,
    name: &OsStr,
    what: What,
    limits: Limits,
) -> Result<Done, Refusal> {
    let tree = rustix::fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|e| {
        Refusal::new("", format!("cannot open the tree: {e}")).of(RefusalKind::of_errno(e))
    })?;
    let result = finish(tree.as_fd(), what, limits);
    if let Err(refusal) = &result
        && what == What::Environment
        && refusal.kind != RefusalKind::NoSpace
    {
        drop(tree);
        if let Err(e) = walk::remove(parent, name) {
            return Err(Refusal::new(
                refusal.entry.clone(),
                format!("{}; it could not be removed: {e}", refusal.reason),
            )
            .of(refusal.kind));
        }
    }
    result
}

/// The word that tells what a refusal is, for the answer of `finish`
/// (`code`): `content`, `limit`, `io` or `no_space`.
pub fn code(kind: RefusalKind) -> &'static str {
    match kind {
        RefusalKind::Content => "content",
        RefusalKind::Limit => "limit",
        RefusalKind::Io => "io",
        RefusalKind::NoSpace => "no_space",
    }
}

/// Whether `name` in `parent` is a directory and not a link: the check the
/// agent makes before it finishes what the Hub names.
pub fn is_plain_dir(parent: BorrowedFd<'_>, name: &OsStr) -> bool {
    rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)
        .map(|stat| rustix::fs::FileType::from_raw_mode(stat.st_mode).is_dir())
        .unwrap_or(false)
}

/// Opens `path` as a directory without following a link in its last part.
pub fn open_tree(path: &std::path::Path) -> io::Result<std::os::fd::OwnedFd> {
    Ok(rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;

    const LIMITS: Limits = Limits {
        max_bytes: 1 << 20,
        max_entries: 100,
        max_depth: 8,
    };

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir_all(out.join("sub/deep")).unwrap();
        std::fs::write(out.join("a.txt"), b"hello").unwrap();
        std::fs::write(out.join("sub/b.bin"), vec![0u8; 3000]).unwrap();
        std::fs::write(out.join("sub/deep/c"), b"").unwrap();
        symlink("a.txt", out.join("link")).unwrap();
        dir
    }

    fn run(dir: &Path, limits: Limits) -> Result<Done, Refusal> {
        let parent = open_tree(dir).unwrap();
        finish_in(parent.as_fd(), OsStr::new("out"), What::Run, limits)
    }

    #[test]
    fn a_runs_output_is_listed_with_sizes_and_links_are_not_followed() {
        let dir = tree();
        let done = run(dir.path(), LIMITS).unwrap();
        let mut files = done.files.clone();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        let listed: Vec<(&str, u64)> = files.iter().map(|f| (f.path.as_str(), f.size)).collect();
        assert_eq!(
            listed,
            [("a.txt", 5), ("sub/b.bin", 3000), ("sub/deep/c", 0)]
        );
        assert_eq!(done.summary.links, 1);
        assert_eq!(done.summary.bytes, 3005);
        // A run's output is left as it was.
        assert!(dir.path().join("out/a.txt").exists());
    }

    fn refused(dir: &Path, limits: Limits) -> Refusal {
        run(dir, limits).unwrap_err()
    }

    #[test]
    fn hostile_output_is_refused_naming_the_entry() {
        // A pipe.
        let dir = tree();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            dir.path().join("out/pipe"),
            rustix::fs::FileType::Fifo,
            Mode::from_bits_truncate(0o600),
            0,
        )
        .unwrap();
        let r = refused(dir.path(), LIMITS);
        assert_eq!(r.kind, RefusalKind::Content);
        assert!(r.entry.contains("pipe"), "{r}");

        // A hard link.
        let dir = tree();
        std::fs::hard_link(dir.path().join("out/a.txt"), dir.path().join("out/twin")).unwrap();
        let r = refused(dir.path(), LIMITS);
        assert_eq!(r.kind, RefusalKind::Content);
        assert!(r.reason.contains("hard link"), "{r}");

        // A set-id file.
        let dir = tree();
        std::fs::set_permissions(
            dir.path().join("out/a.txt"),
            std::fs::Permissions::from_mode(0o4755),
        )
        .unwrap();
        let r = refused(dir.path(), LIMITS);
        assert_eq!(r.kind, RefusalKind::Content);
        assert!(r.reason.contains("set-user-id"), "{r}");

        // A name with a newline.
        let dir = tree();
        std::fs::write(dir.path().join("out/two\nlines"), b"x").unwrap();
        let r = refused(dir.path(), LIMITS);
        assert_eq!(r.kind, RefusalKind::Content);
        assert!(!r.to_string().contains('\n'), "the name is shown escaped");
    }

    #[test]
    fn a_device_is_refused_where_the_container_may_make_one() {
        // Only root may make a device; the test runs where it can, else it
        // says so and passes, as the shim's other tests do.
        if !rustix::process::geteuid().is_root() {
            eprintln!("not root: a device cannot be made; the case is skipped");
            return;
        }
        let dir = tree();
        let made = rustix::fs::mknodat(
            rustix::fs::CWD,
            dir.path().join("out/null"),
            rustix::fs::FileType::CharacterDevice,
            Mode::from_bits_truncate(0o600),
            rustix::fs::makedev(1, 3),
        );
        if made.is_err() {
            eprintln!("this machine does not let the test make a device; skipped");
            return;
        }
        let r = refused(dir.path(), LIMITS);
        assert_eq!(r.kind, RefusalKind::Content);
        assert!(r.entry.contains("null"), "{r}");
    }

    #[test]
    fn the_limits_of_size_entries_and_depth_refuse_with_the_limit_kind_or_the_rule() {
        let dir = tree();
        let r = refused(
            dir.path(),
            Limits {
                max_bytes: 100,
                ..LIMITS
            },
        );
        assert_eq!(r.kind, RefusalKind::Limit, "{r}");
        let r = refused(
            dir.path(),
            Limits {
                max_entries: 3,
                ..LIMITS
            },
        );
        assert_eq!(r.kind, RefusalKind::Limit, "{r}");
        let r = refused(
            dir.path(),
            Limits {
                max_depth: 1,
                ..LIMITS
            },
        );
        // The depth is a rule of the tree's shape, as the walk has it.
        assert!(r.reason.contains("deeper"), "{r}");
    }

    #[test]
    fn a_link_in_place_of_the_tree_is_not_followed() {
        let dir = tree();
        symlink(dir.path().join("out"), dir.path().join("elsewhere")).unwrap();
        let parent = open_tree(dir.path()).unwrap();
        let r = finish_in(parent.as_fd(), OsStr::new("elsewhere"), What::Run, LIMITS).unwrap_err();
        assert!(r.reason.contains("cannot open"), "{r}");
        assert!(is_plain_dir(parent.as_fd(), OsStr::new("out")));
        assert!(!is_plain_dir(parent.as_fd(), OsStr::new("elsewhere")));
    }

    #[test]
    fn an_environment_is_made_read_only_and_a_refused_one_is_removed() {
        let dir = tree();
        let parent = open_tree(dir.path()).unwrap();
        let done = finish_in(parent.as_fd(), OsStr::new("out"), What::Environment, LIMITS).unwrap();
        assert!(done.files.is_empty());
        let mode = |p: &str| {
            std::fs::metadata(dir.path().join(p))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("out"), 0o555);
        assert_eq!(mode("out/sub"), 0o555);
        assert_eq!(mode("out/a.txt"), 0o444);
        // Make it removable again for the temporary directory's clean-up.
        let bad = tempfile::tempdir().unwrap();
        std::fs::create_dir(bad.path().join("env")).unwrap();
        std::fs::write(bad.path().join("env/f"), b"x").unwrap();
        std::fs::hard_link(bad.path().join("env/f"), bad.path().join("env/g")).unwrap();
        let parent = open_tree(bad.path()).unwrap();
        let r =
            finish_in(parent.as_fd(), OsStr::new("env"), What::Environment, LIMITS).unwrap_err();
        assert_eq!(r.kind, RefusalKind::Content);
        assert!(
            !bad.path().join("env").exists(),
            "a refused environment is removed"
        );
        // A run's refused output stays for the Hub to look at.
        std::fs::create_dir(bad.path().join("out")).unwrap();
        std::fs::write(bad.path().join("out/f"), b"x").unwrap();
        std::fs::hard_link(bad.path().join("out/f"), bad.path().join("out/g")).unwrap();
        assert!(finish_in(parent.as_fd(), OsStr::new("out"), What::Run, LIMITS).is_err());
        assert!(bad.path().join("out/f").exists());
        // Restore the finished tree's permissions so that it can be removed.
        for p in ["out/sub/deep", "out/sub", "out"] {
            let _ = std::fs::set_permissions(
                dir.path().join(p),
                std::fs::Permissions::from_mode(0o755),
            );
        }
    }

    #[test]
    fn the_words_for_what_and_why_are_stable() {
        assert_eq!(What::parse("environment"), Some(What::Environment));
        assert_eq!(What::parse("run"), Some(What::Run));
        assert_eq!(What::parse("other"), None);
        assert_eq!(What::Run.as_str(), "run");
        assert_eq!(code(RefusalKind::Content), "content");
        assert_eq!(code(RefusalKind::Limit), "limit");
        assert_eq!(code(RefusalKind::Io), "io");
        assert_eq!(code(RefusalKind::NoSpace), "no_space");
    }
}
