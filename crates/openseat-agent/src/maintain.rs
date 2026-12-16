//! `openseat-agent --maintain ...`: what the application's container of a
//! maintenance pod runs (stage 6, §5; C29, C30, C40).
//!
//! ```text
//! openseat-agent --maintain empty <dir>
//! openseat-agent --maintain finish-environment <dir> <max bytes> <max entries> <max depth> [<name>...]
//! ```
//!
//! A maintenance pod is the one case where a pod does the Hub's work on
//! the volume: the Hub and every pod share one group, and files are made
//! writable by it, but a writer can take the group's rights away, and
//! then only that writer can remove what it made. The pod runs the
//! agent's image as that writer's user id with one directory mounted, no
//! network and no secret; this mode is its command.
//!
//! *   `empty` removes everything inside `<dir>` and leaves `<dir>`, which
//!     is the mount and the Hub's to remove. Every directory beneath it
//!     that this user owns is first given its owner's rights back, so
//!     that it can be entered and emptied. No link is followed.
//! *   `finish-environment` does the finishing checks of an environment
//!     ([`openseat_shim::finish::finish_shared`]) when the agent of the
//!     build's pod did not answer: the names given are removed from the
//!     tree first. On success one line of JSON with the counts is written
//!     to standard output.
//!
//! The status is the answer, and the Hub reads it from the cluster: 0 for
//! done, [`STATUS_REFUSED`] for a tree that breaks a rule or a limit, 1
//! for a failure of reading or writing, 2 for a command line that was not
//! understood. What is written to standard error names entries of the
//! tree and is for the operator.

use openseat_shim::finish::{self, Done};
use openseat_shim::{Limits, RefusalKind, walk};
use rustix::fs::{AtFlags, Mode, OFlags};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// The argument that asks for this mode: the first one.
pub const MAINTAIN_ARGUMENT: &str = "--maintain";

/// The operation that empties a directory.
pub const EMPTY: &str = "empty";

/// The operation that finishes an environment.
pub const FINISH_ENVIRONMENT: &str = "finish-environment";

/// The operation that finishes a run's output when the agent of the
/// run's pod did not (C30): `finish-run <dir> <max bytes> <max entries>
/// <max depth>`.
pub const FINISH_RUN: &str = "finish-run";

/// The status of a tree that was refused for what it holds.
pub const STATUS_REFUSED: u8 = 3;

/// The status of a run's output that passed a limit (`finish-run`).
pub const STATUS_LIMIT: u8 = 4;

/// The deepest a tree is entered to give rights back.
const MAX_DEPTH: u32 = 128;

/// Whether the command line asks for this mode.
pub fn is_maintain_request(words: &[OsString]) -> bool {
    words.first().is_some_and(|w| w == MAINTAIN_ARGUMENT)
}

/// Gives the caller its rights back on every directory beneath `dir`
/// that it owns and cannot enter or change. No link is followed.
fn restore_rights(dir: BorrowedFd<'_>, depth: u32) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Ok(());
    }
    let me = rustix::process::geteuid().as_raw();
    for entry in rustix::fs::Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let name = OsStr::from_bytes(name);
        let Ok(stat) = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) else {
            continue;
        };
        if !rustix::fs::FileType::from_raw_mode(stat.st_mode).is_dir() {
            continue;
        }
        if stat.st_uid == me && stat.st_mode & 0o700 != 0o700 {
            // Through a descriptor of the directory itself: a name that
            // was swapped for a link since the look is not followed.
            finish::chmod_entry(dir, name, &stat, (stat.st_mode & 0o7777) | 0o700)?;
        }
        let flags = OFlags::RDONLY
            | OFlags::DIRECTORY
            | OFlags::NOFOLLOW
            | OFlags::CLOEXEC
            | OFlags::NONBLOCK;
        // One that cannot be entered is another user's: the removal says
        // so by its name.
        if let Ok(child) = rustix::fs::openat(dir, name, flags, Mode::empty()) {
            restore_rights(child.as_fd(), depth + 1)?;
        }
    }
    Ok(())
}

/// Removes everything inside `dir` and leaves it.
pub fn empty(dir: &Path) -> io::Result<()> {
    let top = finish::open_tree(dir)?;
    restore_rights(top.as_fd(), 1)?;
    walk::empty_dir(top.as_fd())
}

/// The counts of a finished tree, as one JSON object.
pub fn done_json(done: &Done) -> serde_json::Value {
    let s = &done.summary;
    serde_json::json!({
        "entries": s.entries,
        "directories": s.directories,
        "files": s.files,
        "links": s.links,
        "bytes": s.bytes,
        "depth": s.depth,
    })
}

/// Whether `name` names one entry of a directory: not empty, not `.` or
/// `..`, and without `/` or NUL.
pub fn is_entry_name(name: &OsStr) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes != b"."
        && bytes != b".."
        && !bytes.contains(&b'/')
        && !bytes.contains(&0)
}

fn number<T: std::str::FromStr>(word: &OsString) -> Option<T> {
    word.to_str()?.parse().ok()
}

/// Runs the mode for a command line that begins with
/// [`MAINTAIN_ARGUMENT`], and answers the status.
pub fn run(words: &[OsString]) -> u8 {
    let usage = || {
        eprintln!(
            "openseat-agent: `{MAINTAIN_ARGUMENT}` takes `{EMPTY} <dir>`, \
             `{FINISH_ENVIRONMENT} <dir> <max bytes> <max entries> <max depth> [<name>...]` or \
             `{FINISH_RUN} <dir> <max bytes> <max entries> <max depth>`"
        );
        2
    };
    match words.get(1).and_then(|w| w.to_str()) {
        Some(EMPTY) => {
            let [_, _, dir] = words else { return usage() };
            match empty(Path::new(dir)) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("openseat-agent: the directory was not emptied: {e}");
                    1
                }
            }
        }
        Some(FINISH_ENVIRONMENT) => {
            let (Some(dir), Some(bytes), Some(entries), Some(depth)) = (
                words.get(2),
                words.get(3).and_then(number::<u64>),
                words.get(4).and_then(number::<u64>),
                words.get(5).and_then(number::<u32>),
            ) else {
                return usage();
            };
            let limits = Limits {
                max_bytes: bytes,
                max_entries: entries,
                max_depth: depth,
            };
            let remove: Vec<&OsStr> = words.iter().skip(6).map(OsString::as_os_str).collect();
            // Names of entries directly in the tree, and nothing that
            // leads out of it or into it.
            if !remove.iter().all(|name| is_entry_name(name)) {
                return usage();
            }
            let top = match finish::open_tree(Path::new(dir)) {
                Ok(top) => top,
                Err(e) => {
                    eprintln!("openseat-agent: the tree cannot be opened: {e}");
                    return 1;
                }
            };
            match finish::finish_shared(top.as_fd(), &remove, limits) {
                Ok(done) => {
                    println!("{}", done_json(&done));
                    0
                }
                Err(refusal) => {
                    eprintln!("openseat-agent: the environment is refused: {refusal}");
                    match refusal.kind {
                        RefusalKind::Content | RefusalKind::Limit => STATUS_REFUSED,
                        RefusalKind::Io | RefusalKind::NoSpace => 1,
                    }
                }
            }
        }
        Some(FINISH_RUN) => {
            let [_, _, dir, bytes, entries, depth] = words else {
                return usage();
            };
            let (Some(bytes), Some(entries), Some(depth)) = (
                number::<u64>(bytes),
                number::<u64>(entries),
                number::<u32>(depth),
            ) else {
                return usage();
            };
            let limits = Limits {
                max_bytes: bytes,
                max_entries: entries,
                max_depth: depth,
            };
            let top = match finish::open_tree(Path::new(dir)) {
                Ok(top) => top,
                Err(e) => {
                    eprintln!("openseat-agent: the tree cannot be opened: {e}");
                    return 1;
                }
            };
            match finish::finish_run_shared(top.as_fd(), limits) {
                Ok(done) => {
                    println!("{}", done_json(&done));
                    0
                }
                Err(refusal) => {
                    eprintln!("openseat-agent: the run's output is refused: {refusal}");
                    match refusal.kind {
                        RefusalKind::Content => STATUS_REFUSED,
                        RefusalKind::Limit => STATUS_LIMIT,
                        RefusalKind::Io | RefusalKind::NoSpace => 1,
                    }
                }
            }
        }
        _ => usage(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn words(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn a_directory_whose_writer_took_every_right_away_is_emptied_and_left() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(data.join("kept/inner")).unwrap();
        std::fs::write(data.join("kept/inner/file"), b"x").unwrap();
        std::os::unix::fs::symlink("/", data.join("link")).unwrap();
        let set = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set(&data.join("kept/inner"), 0o000);
        set(&data.join("kept"), 0o500);
        let line = words(&[MAINTAIN_ARGUMENT, EMPTY, data.to_str().unwrap()]);
        assert!(is_maintain_request(&line));
        assert_eq!(run(&line), 0);
        assert!(data.is_dir());
        assert_eq!(std::fs::read_dir(&data).unwrap().count(), 0);
        // The link was removed, not followed.
        assert!(Path::new("/").is_dir());
    }

    #[test]
    fn a_runs_output_is_finished_and_its_status_tells_content_from_a_limit() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("output");
        std::fs::create_dir_all(out.join("sub")).unwrap();
        std::fs::write(out.join("sub/a"), b"12345").unwrap();
        let path = out.to_str().unwrap();
        let finish = |bytes: &str| {
            run(&words(&[
                MAINTAIN_ARGUMENT,
                FINISH_RUN,
                path,
                bytes,
                "10",
                "4",
            ]))
        };
        assert_eq!(finish("3"), STATUS_LIMIT);
        assert_eq!(finish("100"), 0);
        let mode = std::fs::metadata(out.join("sub/a"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o440);
        std::os::unix::fs::symlink("/", out.join("link")).unwrap();
        assert_eq!(finish("100"), STATUS_REFUSED);
        assert_eq!(
            run(&words(&[
                MAINTAIN_ARGUMENT,
                FINISH_RUN,
                path,
                "1",
                "2",
                "3",
                "x"
            ])),
            2
        );
    }

    #[test]
    fn the_status_tells_a_refused_tree_from_a_fault_and_from_a_bad_command() {
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join("env");
        std::fs::create_dir_all(env.join("scratch")).unwrap();
        std::fs::write(env.join("a"), b"12345").unwrap();
        let path = env.to_str().unwrap();
        let finish = |bytes: &str| {
            run(&words(&[
                MAINTAIN_ARGUMENT,
                FINISH_ENVIRONMENT,
                path,
                bytes,
                "10",
                "4",
                "scratch",
            ]))
        };
        assert_eq!(finish("3"), STATUS_REFUSED);
        assert_eq!(finish("100"), 0);
        assert!(!env.join("scratch").exists());
        // A name that is no single entry is a bad command, and nothing
        // is removed or finished.
        std::fs::create_dir_all(env.join("scratch")).unwrap();
        for name in [".", "..", "scratch/..", "a/b", ""] {
            let line = words(&[
                MAINTAIN_ARGUMENT,
                FINISH_ENVIRONMENT,
                path,
                "100",
                "10",
                "4",
                name,
            ]);
            assert_eq!(run(&line), 2, "{name:?}");
        }
        assert!(env.join("scratch").exists() && dir.path().exists());
        assert_eq!(run(&words(&[MAINTAIN_ARGUMENT, "other"])), 2);
        assert_eq!(run(&words(&[MAINTAIN_ARGUMENT, EMPTY])), 2);
        let gone = dir.path().join("gone");
        assert_eq!(
            run(&words(&[MAINTAIN_ARGUMENT, EMPTY, gone.to_str().unwrap()])),
            1
        );
        assert!(!is_maintain_request(&words(&["--instance", "x"])));
    }
}
