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

/// The mode of a directory of an environment on a shared volume: its
/// writer's and the volume group's, with no set-group-id bit.
pub const SHARED_DIR_MODE: u32 = 0o770;

/// The deepest an environment on a shared volume is prepared for its
/// check: the deepest any walk goes.
const SHARED_DEPTH: u32 = crate::DEPTH_CEILING;

fn refused(what: &str, name: &OsStr, e: rustix::io::Errno) -> Refusal {
    Refusal::new(
        crate::names::show(crate::names::os(name)),
        format!("{what}: {e}"),
    )
    .of(RefusalKind::of_errno(e))
}

/// Gives the entry `name` of `dir` the mode `mode` through a descriptor
/// of the entry itself: it is opened with `O_PATH | O_NOFOLLOW`, checked
/// to be the file `seen` (what `statat` saw of the name), and changed by
/// that descriptor. A name that was swapped for a link, or for anything
/// else, between the look and the change is refused, and nothing a link
/// points to is ever changed. `EXDEV` says that it was swapped.
pub fn chmod_entry(
    dir: BorrowedFd<'_>,
    name: &OsStr,
    seen: &rustix::fs::Stat,
    mode: u32,
) -> Result<(), rustix::io::Errno> {
    use std::os::fd::AsRawFd;
    let entry = rustix::fs::openat(
        dir,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let now = rustix::fs::fstat(&entry)?;
    let kind = |stat: &rustix::fs::Stat| rustix::fs::FileType::from_raw_mode(stat.st_mode);
    if now.st_dev != seen.st_dev
        || now.st_ino != seen.st_ino
        || kind(&now) != kind(seen)
        || kind(&now) == rustix::fs::FileType::Symlink
    {
        return Err(rustix::io::Errno::XDEV);
    }
    // A descriptor opened with `O_PATH` is changed through its name
    // under `/proc`, which is the open file and never a path looked up
    // again.
    rustix::fs::chmod(
        format!("/proc/self/fd/{}", entry.as_raw_fd()),
        Mode::from_bits_truncate(mode),
    )
}

/// How far [`beneath`] goes: the limits' entries and levels, applied
/// while it walks, so that a tree over them is refused before it is
/// walked (or changed) further than they allow.
struct Bound {
    limits: Limits,
    seen: u64,
}

impl Bound {
    fn of(limits: Limits) -> Bound {
        Bound { limits, seen: 0 }
    }
}

/// Calls `each` for every entry beneath `dir` with the directory that
/// holds it, its name and what `statat` saw of it, a directory before
/// what it holds when `each` answers `true` for it. No link is followed.
/// An entry deeper than the limits allow, or one more than they allow,
/// is refused as the walk of [`walk::check`] refuses it, before `each`
/// sees it.
fn beneath(
    dir: BorrowedFd<'_>,
    depth: u32,
    bound: &mut Bound,
    each: &mut dyn FnMut(BorrowedFd<'_>, &OsStr, &rustix::fs::Stat) -> Result<bool, Refusal>,
) -> Result<(), Refusal> {
    use std::os::unix::ffi::OsStrExt;
    if depth > SHARED_DEPTH {
        return Err(Refusal::new("", "the tree is deeper than any walk goes"));
    }
    let list = rustix::fs::Dir::read_from(dir).map_err(|e| {
        Refusal::new("", format!("a directory cannot be read: {e}")).of(RefusalKind::of_errno(e))
    })?;
    for entry in list {
        let entry = entry.map_err(|e| {
            Refusal::new("", format!("a directory cannot be read: {e}"))
                .of(RefusalKind::of_errno(e))
        })?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let name = OsStr::from_bytes(name);
        let shown = || crate::names::show(crate::names::os(name));
        if depth > bound.limits.depth() {
            return Err(Refusal::new(
                shown(),
                format!("is deeper than the {} levels allowed", bound.limits.depth()),
            ));
        }
        if bound.seen >= bound.limits.max_entries {
            return Err(Refusal::new(
                shown(),
                format!(
                    "is one entry more than the {} allowed",
                    bound.limits.max_entries
                ),
            )
            .of(RefusalKind::Limit));
        }
        bound.seen += 1;
        let stat = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(rustix::io::Errno::NOENT) => continue,
            Err(e) => return Err(refused("cannot be looked at", name, e)),
        };
        if !each(dir, name, &stat)? {
            continue;
        }
        let child = rustix::fs::openat(
            dir,
            name,
            OFlags::RDONLY
                | OFlags::DIRECTORY
                | OFlags::NOFOLLOW
                | OFlags::CLOEXEC
                | OFlags::NONBLOCK,
            Mode::empty(),
        )
        .map_err(|e| refused("cannot be opened", name, e))?;
        beneath(child.as_fd(), depth + 1, bound, each)?;
    }
    Ok(())
}

fn is_dir(stat: &rustix::fs::Stat) -> bool {
    rustix::fs::FileType::from_raw_mode(stat.st_mode).is_dir()
}

/// Finishes an environment that a build wrote on a shared volume (stage
/// 6, §5): the tree whose top is open as `tree`, a directory of the
/// volume that the Hub made and that this process, the build's user, has
/// mounted.
///
/// On such a volume nothing depends on who owns a file: the Hub and
/// every pod share one group, the Hub removes directories itself, and an
/// environment is read-only where it is mounted read-only. So the tree
/// is not made the caller's own, as [`What::Environment`] makes it; the
/// top stays the Hub's. In this order:
///
/// 1.  The names of `remove` directly in the tree (the build's scratch)
///     are removed.
/// 2.  Every directory beneath the top is given [`SHARED_DIR_MODE`]: its
///     writer's and the group's, so that the check can enter it and the
///     Hub can remove it. A volume whose top has the set-group-id bit
///     gives it to every directory made beneath; it is cleared here, and
///     only on directories, since the tree rules refuse the bit.
/// 3.  Stage 1's checks: the tree rules and the limits ([`walk::check`]).
/// 4.  Every regular file loses its write bits and gains the group's
///     read bit (and its execute bit where the writer had one).
///
/// Nothing but this process may write to the tree meanwhile: the Hub asks
/// only after the cluster reported the build's container as terminated
/// (C31). A tree that is refused is left as it is; the Hub removes it.
pub fn finish_shared(
    tree: BorrowedFd<'_>,
    remove: &[&OsStr],
    limits: Limits,
) -> Result<Done, Refusal> {
    for name in remove {
        walk::remove(tree, name).map_err(|e| {
            Refusal::new(
                crate::names::show(crate::names::os(name)),
                format!("the build's scratch cannot be removed: {e}"),
            )
            .of(RefusalKind::Io)
        })?;
    }
    beneath(tree, 1, &mut Bound::of(limits), &mut |dir, name, stat| {
        if !is_dir(stat) {
            return Ok(false);
        }
        if stat.st_mode & 0o7777 != SHARED_DIR_MODE {
            chmod_entry(dir, name, stat, SHARED_DIR_MODE)
                .map_err(|e| refused("cannot be given the directory's mode", name, e))?;
        }
        Ok(true)
    })?;
    let summary = walk::check(tree, limits)?;
    beneath(tree, 1, &mut Bound::of(limits), &mut |dir, name, stat| {
        if is_dir(stat) {
            return Ok(true);
        }
        if rustix::fs::FileType::from_raw_mode(stat.st_mode).is_file() {
            let mode = if stat.st_mode & 0o100 == 0 {
                0o440
            } else {
                0o550
            };
            if stat.st_mode & 0o7777 != mode {
                chmod_entry(dir, name, stat, mode)
                    .map_err(|e| refused("cannot be made read-only", name, e))?;
            }
        }
        Ok(false)
    })?;
    Ok(Done {
        summary,
        files: Vec::new(),
    })
}

/// Finishes a run's output on a shared volume (stage 6, §5, C30): the
/// tree whose top is open as `tree`, the run's output directory, which
/// the Hub made and this process, the run's user, has mounted.
///
/// As [`finish_shared`] does for an environment, the tree is made the
/// group's to read and to remove, and nothing is given away: every
/// directory beneath the top gets [`SHARED_DIR_MODE`] (no set-group-id
/// bit, which the tree rules refuse), the tree is checked by stage 2a's
/// rules and limits and its regular files are listed with their sizes
/// ([`walk::list_files`]); a symbolic link in it is refused, as the
/// Hub refuses one in its copy; and then every regular file loses its write
/// bits and gains the group's read bit. The Hub copies the tree out
/// itself and compares what it read with the list. A tree that is
/// refused is left as it is; the Hub removes it.
pub fn finish_run_shared(tree: BorrowedFd<'_>, limits: Limits) -> Result<Done, Refusal> {
    beneath(tree, 1, &mut Bound::of(limits), &mut |dir, name, stat| {
        // An output holds files and directories only: the Hub refuses a
        // link in its copy, and it is refused here first, by its name.
        if rustix::fs::FileType::from_raw_mode(stat.st_mode).is_symlink() {
            return Err(Refusal::new(
                crate::names::show(crate::names::os(name)),
                "is a symbolic link, which an output may not hold",
            ));
        }
        if !is_dir(stat) {
            return Ok(false);
        }
        if stat.st_mode & 0o7777 != SHARED_DIR_MODE {
            chmod_entry(dir, name, stat, SHARED_DIR_MODE)
                .map_err(|e| refused("cannot be given the directory's mode", name, e))?;
        }
        Ok(true)
    })?;
    let (summary, files) = walk::list_files(tree, limits)?;
    beneath(tree, 1, &mut Bound::of(limits), &mut |dir, name, stat| {
        if is_dir(stat) {
            return Ok(true);
        }
        if rustix::fs::FileType::from_raw_mode(stat.st_mode).is_file() {
            let mode = if stat.st_mode & 0o100 == 0 {
                0o440
            } else {
                0o550
            };
            if stat.st_mode & 0o7777 != mode {
                chmod_entry(dir, name, stat, mode)
                    .map_err(|e| refused("cannot be made read-only", name, e))?;
            }
        }
        Ok(false)
    })?;
    Ok(Done { summary, files })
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

    /// How many directories beneath `top` have the shared directory
    /// mode.
    fn shared_dirs(top: &Path) -> usize {
        let mut found = 0;
        let mut todo = vec![top.to_path_buf()];
        while let Some(dir) = todo.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let meta = std::fs::symlink_metadata(entry.path()).unwrap();
                if meta.is_dir() {
                    if meta.permissions().mode() & 0o7777 == SHARED_DIR_MODE {
                        found += 1;
                    }
                    todo.push(entry.path());
                }
            }
        }
        found
    }

    /// L2: the limits' entries and levels bound the walk that gives the
    /// directories their mode, for a run's output and an environment
    /// alike: a tree over them is refused, and what lies beyond the
    /// bound is not changed.
    #[test]
    fn a_tree_over_the_bound_is_refused_before_it_is_changed_beyond_it() {
        let wide = |dir: &Path| {
            for n in 0..8 {
                let d = dir.join(format!("d{n}"));
                std::fs::create_dir_all(&d).unwrap();
                std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
        };
        let deep = |dir: &Path| {
            let mut d = dir.to_path_buf();
            for n in 0..6 {
                d = d.join(format!("l{n}"));
                std::fs::create_dir(&d).unwrap();
                std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
        };
        let few = Limits {
            max_bytes: 1 << 20,
            max_entries: 3,
            max_depth: 32,
        };
        let shallow = Limits {
            max_bytes: 1 << 20,
            max_entries: 1000,
            max_depth: 2,
        };
        for env in [false, true] {
            let finish = |top: &Path, limits: Limits| {
                let fd = open_tree(top).unwrap();
                if env {
                    finish_shared(fd.as_fd(), &[], limits)
                } else {
                    finish_run_shared(fd.as_fd(), limits)
                }
            };
            let dir = tempfile::tempdir().unwrap();
            let top = dir.path().join("wide");
            std::fs::create_dir(&top).unwrap();
            wide(&top);
            let refusal = finish(&top, few).unwrap_err();
            assert_eq!(refusal.kind, RefusalKind::Limit, "{refusal}");
            assert!(shared_dirs(&top) <= 3, "env {env}: {}", shared_dirs(&top));
            let top = dir.path().join("deep");
            std::fs::create_dir(&top).unwrap();
            deep(&top);
            let refusal = finish(&top, shallow).unwrap_err();
            assert!(refusal.to_string().contains("deeper"), "{refusal}");
            assert!(shared_dirs(&top) <= 2, "env {env}: {}", shared_dirs(&top));
        }
    }

    #[test]
    fn a_link_in_a_shared_run_output_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("index.html"), b"<p>hi</p>\n").unwrap();
        std::os::unix::fs::symlink("/", out.join("root")).unwrap();
        let top = open_tree(&out).unwrap();
        let refusal = finish_run_shared(top.as_fd(), LIMITS).unwrap_err();
        assert_eq!(refusal.kind, RefusalKind::Content);
        assert!(
            refusal.reason.contains("symbolic link"),
            "{}",
            refusal.reason
        );
    }

    /// A run's output on a shared volume: directories the group's to
    /// enter and remove, files the group's to read and nobody's to
    /// write, the files listed with their sizes; a link in it is refused
    /// naming it, and nothing a link points to is changed.
    #[test]
    fn a_shared_run_output_is_listed_and_made_the_groups_to_read() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir_all(out.join("sub")).unwrap();
        std::fs::write(out.join("index.html"), b"<p>hi</p>\n").unwrap();
        std::fs::write(out.join("sub/run.sh"), b"#!/bin/sh\n").unwrap();
        let mode = |p: &Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
        };
        mode(&out.join("sub/run.sh"), 0o700);
        mode(&out.join("index.html"), 0o600);
        mode(&out.join("sub"), 0o2700);
        let top = open_tree(&out).unwrap();
        let done = finish_run_shared(top.as_fd(), LIMITS).unwrap();
        let mut files = done.files.clone();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(
            files,
            vec![
                FileEntry {
                    path: "index.html".to_owned(),
                    size: 10
                },
                FileEntry {
                    path: "sub/run.sh".to_owned(),
                    size: 10
                },
            ]
        );
        assert_eq!((done.summary.files, done.summary.bytes), (2, 20));
        let got = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(got(&out.join("sub")), 0o770);
        assert_eq!(got(&out.join("index.html")), 0o440);
        assert_eq!(got(&out.join("sub/run.sh")), 0o550);

        let victim = dir.path().join("victim");
        std::fs::write(&victim, b"x").unwrap();
        mode(&victim, 0o600);
        symlink(&victim, out.join("qx-link")).unwrap();
        let refusal = finish_run_shared(top.as_fd(), LIMITS).unwrap_err();
        assert!(refusal.to_string().contains("qx-link"), "{refusal}");
        assert_eq!(refusal.kind, RefusalKind::Content);
        assert_eq!(got(&victim), 0o600, "what a link points to is not changed");
    }

    fn run(dir: &Path, limits: Limits) -> Result<Done, Refusal> {
        let parent = open_tree(dir).unwrap();
        finish_in(parent.as_fd(), OsStr::new("out"), What::Run, limits)
    }

    #[test]
    fn an_environment_on_a_shared_volume_is_checked_and_left_removable() {
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join("env");
        std::fs::create_dir_all(env.join("lib/deep")).unwrap();
        std::fs::create_dir_all(env.join(".scratch/cache")).unwrap();
        std::fs::write(env.join(".scratch/cache/x"), b"scratch").unwrap();
        std::fs::write(env.join("lib/a.py"), b"hello").unwrap();
        std::fs::write(env.join("lib/run"), b"#!").unwrap();
        // What a volume with a set-group-id top gives every directory,
        // and a writer that took the group's rights away.
        let set = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set(&env.join("lib/run"), 0o700);
        set(&env.join("lib/a.py"), 0o600);
        set(&env.join("lib/deep"), 0o2700);
        set(&env.join("lib"), 0o2770);
        let top = open_tree(&env).unwrap();
        let done = finish_shared(top.as_fd(), &[OsStr::new(".scratch")], LIMITS).unwrap();
        assert_eq!(done.summary.files, 2);
        assert_eq!(done.summary.bytes, 7);
        assert!(!env.join(".scratch").exists());
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&env.join("lib")), 0o770);
        assert_eq!(mode(&env.join("lib/deep")), 0o770);
        assert_eq!(mode(&env.join("lib/a.py")), 0o440);
        assert_eq!(mode(&env.join("lib/run")), 0o550);
        // A set-user-id file is refused by stage 1's rules, and the tree
        // is left for the Hub to remove.
        std::fs::write(env.join("lib/su"), b"x").unwrap();
        set(&env.join("lib/su"), 0o4755);
        let refused = finish_shared(top.as_fd(), &[], LIMITS).unwrap_err();
        assert!(refused.reason.contains("set-user-id"), "{refused}");
        assert!(env.join("lib/su").exists());
        // A limit is a limit.
        std::fs::remove_file(env.join("lib/su")).unwrap();
        let small = Limits {
            max_bytes: 3,
            ..LIMITS
        };
        let refused = finish_shared(top.as_fd(), &[], small).unwrap_err();
        assert_eq!(refused.kind, RefusalKind::Limit);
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

    /// L4: a mode is given to the entry that was looked at and to
    /// nothing else. A name swapped for a link after the look is refused
    /// and what the link points to keeps its mode; so is a name swapped
    /// for another file.
    #[test]
    fn a_mode_is_given_to_the_entry_seen_and_never_through_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().join("top");
        std::fs::create_dir(&top).unwrap();
        let aside = dir.path().join("aside");
        std::fs::write(&aside, b"x").unwrap();
        std::fs::set_permissions(&aside, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(top.join("file"), b"x").unwrap();
        std::fs::create_dir(top.join("sub")).unwrap();
        let fd = open_tree(&top).unwrap();
        let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777;
        let look = |name: &str| {
            rustix::fs::statat(&fd, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW).unwrap()
        };
        // The entry that was seen: a file and a directory.
        let seen = look("file");
        chmod_entry(fd.as_fd(), OsStr::new("file"), &seen, 0o640).unwrap();
        assert_eq!(mode(&top.join("file")), 0o640);
        let seen_dir = look("sub");
        chmod_entry(fd.as_fd(), OsStr::new("sub"), &seen_dir, 0o2770).unwrap();
        assert_eq!(mode(&top.join("sub")), 0o2770);
        // Swapped for a link to a file outside after the look.
        std::fs::remove_file(top.join("file")).unwrap();
        symlink(&aside, top.join("file")).unwrap();
        assert_eq!(
            chmod_entry(fd.as_fd(), OsStr::new("file"), &seen, 0o666),
            Err(rustix::io::Errno::XDEV)
        );
        assert_eq!(mode(&aside), 0o600);
        // A link that was seen as one is not changed either.
        let seen_link = look("file");
        assert!(chmod_entry(fd.as_fd(), OsStr::new("file"), &seen_link, 0o666).is_err());
        assert_eq!(mode(&aside), 0o600);
        // Swapped for another file.
        std::fs::remove_file(top.join("file")).unwrap();
        std::fs::write(top.join("file"), b"other").unwrap();
        std::fs::set_permissions(top.join("file"), std::fs::Permissions::from_mode(0o600)).unwrap();
        let swapped = chmod_entry(fd.as_fd(), OsStr::new("file"), &seen, 0o666);
        // The same inode number can be given again to the new file; then
        // it is the file of that name and is changed.
        if look("file").st_ino != seen.st_ino {
            assert_eq!(swapped, Err(rustix::io::Errno::XDEV));
            assert_eq!(mode(&top.join("file")), 0o600);
        }
    }
}
