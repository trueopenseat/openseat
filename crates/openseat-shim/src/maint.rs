//! `shim maint`: the file work of a maintenance container (C90).
//!
//! ```text
//! shim maint empty <tree>
//! shim maint clear <tree>
//! shim maint mkdir <path> <uid> <gid> <mode>
//! shim maint check-dir <path> <uid> <gid> <mode>
//! shim maint remove <parent> <name>
//! shim maint finish-build <tree>
//! shim maint pack <tree> <archive> [<limits>]
//! shim maint unpack <archive> <tree> <uid> <gid> [<limits>]
//! ```
//!
//! `<limits>` are `--max-bytes <n>`, `--max-entries <n>` and
//! `--max-depth <n>`, each at most once; each left out is [`DEFAULT`]'s.
//!
//! The paths are the mounts the Hub gave the container. Each is opened
//! with `O_NOFOLLOW` on its last part; everything beneath it is reached
//! through open directories by the library's rules. The exit status
//! answers: 0 done (for `empty`: the tree has no entry), 1 refused or
//! failed (for `empty`: the tree has an entry), 2 not understood. A
//! refusal names the entry on standard error, one line.
//!
//! `mkdir` makes the directory and gives it its owner and mode; when it
//! cannot give them, it removes the directory it made, so that a failed
//! `mkdir` never leaves a directory of the wrong owner. `check-dir`
//! answers whether `<path>` is a directory (not a link) with exactly that
//! owner, group and mode: 0 yes, 1 no (something else, or another owner or
//! mode, said on standard error), 3 there is nothing at `<path>` (C122(7):
//! the Hub tells a tree that is gone from one that is another id's).
//!
//! `empty` only answers whether the tree has an entry. `clear` removes
//! every entry of the tree and leaves the tree: what a runtime directory
//! needs that its owner could not remove (C94). Like `remove` it removes
//! names only, follows no link and refuses a mount point.

use openseat_shim::{Limits, archive, walk};
use rustix::fs::{FileType, Gid, Mode, OFlags, Uid};
use std::ffi::{OsStr, OsString};
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;

/// The limits of `pack` and `unpack` when none are given.
pub const DEFAULT: Limits = Limits {
    max_bytes: 64 * 1024 * 1024 * 1024,
    max_entries: 1_000_000,
    max_depth: 128,
};

const USAGE: &str = "`maint` takes `empty <tree>`, `clear <tree>`, \
    `mkdir <path> <uid> <gid> <mode>`, `check-dir <path> <uid> <gid> <mode>`, \
    `remove <parent> <name>`, `finish-build <tree>`, `pack <tree> <archive>` or \
    `unpack <archive> <tree> <uid> <gid>`";

fn fail(why: impl std::fmt::Display) -> u8 {
    eprintln!("openseat-shim: {why}");
    1
}

fn usage(why: &str) -> u8 {
    eprintln!("openseat-shim: {why}; {USAGE}");
    2
}

fn open_dir(path: &Path) -> Result<OwnedFd, String> {
    rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|e| format!("cannot open the directory {}: {e}", path.display()))
}

/// The directory that holds `path`, opened, and `path`'s last part.
fn parent_of(path: &Path) -> Result<(OwnedFd, &OsStr), String> {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if path.is_absolute() => Ok((open_dir(parent)?, name)),
        _ => Err(format!(
            "{} is not an absolute path with a last part",
            path.display()
        )),
    }
}

fn number<T: std::str::FromStr>(text: &OsString, what: &str) -> Result<T, String> {
    text.to_str()
        .and_then(|t| t.parse().ok())
        .ok_or_else(|| format!("{what} `{}` is not a number", text.to_string_lossy()))
}

fn limits(rest: &[OsString]) -> Result<Limits, String> {
    let mut out = DEFAULT;
    let mut seen = Vec::new();
    let mut it = rest.iter();
    while let Some(flag) = it.next() {
        let name = flag.to_str().unwrap_or("");
        let Some(value) = it.next() else {
            return Err(format!("`{name}` needs a value"));
        };
        if seen.contains(&name) {
            return Err(format!("`{name}` is given twice"));
        }
        match name {
            "--max-bytes" => out.max_bytes = number(value, "--max-bytes")?,
            "--max-entries" => out.max_entries = number(value, "--max-entries")?,
            "--max-depth" => out.max_depth = number(value, "--max-depth")?,
            _ => return Err(format!("`{}` is not a limit", flag.to_string_lossy())),
        }
        seen.push(name);
    }
    Ok(out)
}

/// Runs `maint`.
pub fn run(args: &[OsString]) -> u8 {
    let Some((operation, rest)) = args.split_first() else {
        return usage("`maint` needs an operation");
    };
    let result = match (operation.to_str(), rest) {
        (Some("empty"), [tree]) => {
            return match open_dir(Path::new(tree))
                .and_then(|dir| walk::is_empty(dir.as_fd()).map_err(|e| e.to_string()))
            {
                Ok(true) => 0,
                Ok(false) => 1,
                Err(why) => {
                    eprintln!("openseat-shim: {why}");
                    2
                }
            };
        }
        (Some("clear"), [tree]) => open_dir(Path::new(tree))
            .and_then(|dir| walk::empty_dir(dir.as_fd()).map_err(|e| e.to_string())),
        (Some("mkdir"), [path, uid, gid, mode]) => mkdir(Path::new(path), uid, gid, mode),
        (Some("check-dir"), [path, uid, gid, mode]) => {
            return match check_dir(Path::new(path), uid, gid, mode) {
                Ok(true) => 0,
                Ok(false) => {
                    eprintln!(
                        "openseat-shim: there is nothing at {}",
                        Path::new(path).display()
                    );
                    3
                }
                Err(why) => fail(why),
            };
        }
        (Some("remove"), [parent, name]) => open_dir(Path::new(parent))
            .and_then(|dir| walk::remove(dir.as_fd(), name).map_err(|e| e.to_string())),
        (Some("finish-build"), [tree]) => finish_build(Path::new(tree)),
        (Some("pack"), [tree, archive, limits @ ..]) => {
            pack(Path::new(tree), Path::new(archive), limits)
        }
        (Some("unpack"), [archive, tree, uid, gid, limits @ ..]) => {
            unpack(Path::new(archive), Path::new(tree), uid, gid, limits)
        }
        _ => return usage("the operation or its arguments are not understood"),
    };
    match result {
        Ok(()) => 0,
        Err(why) => fail(why),
    }
}

/// The owner, group and mode of `mkdir` and `check-dir`.
fn ids_and_mode(
    uid: &OsString,
    gid: &OsString,
    mode: &OsString,
) -> Result<(u32, u32, u32), String> {
    let uid: u32 = number(uid, "the user")?;
    let gid: u32 = number(gid, "the group")?;
    let mode = mode
        .to_str()
        .and_then(|t| u32::from_str_radix(t, 8).ok())
        .filter(|m| *m <= 0o777)
        .ok_or("the mode is not an octal mode of at most 0777")?;
    Ok((uid, gid, mode))
}

fn mkdir(path: &Path, uid: &OsString, gid: &OsString, mode: &OsString) -> Result<(), String> {
    let (uid, gid, mode) = ids_and_mode(uid, gid, mode)?;
    let (parent, name) = parent_of(path)?;
    rustix::fs::mkdirat(&parent, name, Mode::from_bits_truncate(0o700))
        .map_err(|e| format!("cannot make {}: {e}", path.display()))?;
    let given = rustix::fs::openat(&parent, name, walk_dir_flags(), Mode::empty())
        .map_err(|e| format!("cannot open {}: {e}", path.display()))
        .and_then(|dir| {
            rustix::fs::fchown(&dir, Some(Uid::from_raw(uid)), Some(Gid::from_raw(gid)))
                .map_err(|e| format!("cannot give {} to {uid}:{gid}: {e}", path.display()))?;
            rustix::fs::fchmod(&dir, Mode::from_bits_truncate(mode))
                .map_err(|e| format!("cannot give {} its mode: {e}", path.display()))
        });
    if let Err(why) = given {
        // Not left with the wrong owner or mode (C120(6)).
        let removed = match rustix::fs::unlinkat(&parent, name, rustix::fs::AtFlags::REMOVEDIR) {
            Ok(()) => "it was removed".to_owned(),
            Err(e) => format!("it could not be removed: {e}"),
        };
        return Err(format!("{why}; {removed}"));
    }
    Ok(())
}

/// `Ok(true)` as asked, `Ok(false)` nothing there, `Err` anything else.
fn check_dir(path: &Path, uid: &OsString, gid: &OsString, mode: &OsString) -> Result<bool, String> {
    let (uid, gid, mode) = ids_and_mode(uid, gid, mode)?;
    let (parent, name) = parent_of(path)?;
    let stat = match rustix::fs::statat(&parent, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(rustix::io::Errno::NOENT) => return Ok(false),
        Err(e) => return Err(format!("cannot look at {}: {e}", path.display())),
    };
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Err(format!("{} is not a directory", path.display()));
    }
    let found = stat.st_mode & 0o7777;
    if (stat.st_uid, stat.st_gid, found) != (uid, gid, mode) {
        return Err(format!(
            "{} is {}:{} with mode {found:04o}, not {uid}:{gid} with {mode:04o}",
            path.display(),
            stat.st_uid,
            stat.st_gid
        ));
    }
    Ok(true)
}

fn walk_dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK
}

/// Checks an environment its build wrote, then makes it this container's
/// id 0's (the runtime user's) and read-only; on a refusal removes it.
fn finish_build(tree: &Path) -> Result<(), String> {
    let (parent, name) = parent_of(tree)?;
    let finished = open_dir(tree).and_then(|dir| {
        walk::check(dir.as_fd(), DEFAULT).map_err(|r| r.to_string())?;
        walk::make_read_only(dir.as_fd()).map_err(|e| e.to_string())
    });
    if let Err(why) = finished {
        let removed = walk::remove(parent.as_fd(), name)
            .map(|()| "it was removed".to_owned())
            .unwrap_or_else(|e| format!("it could not be removed: {e}"));
        return Err(format!("the environment was refused: {why}; {removed}"));
    }
    Ok(())
}

fn pack(tree: &Path, archive_path: &Path, rest: &[OsString]) -> Result<(), String> {
    let limits = limits(rest)?;
    let dir = open_dir(tree)?;
    let (parent, name) = parent_of(archive_path)?;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = rustix::fs::openat(&parent, name, flags, Mode::from_bits_truncate(0o644))
        .map_err(|e| format!("cannot make the archive {}: {e}", archive_path.display()))?;
    rustix::fs::fchmod(&fd, Mode::from_bits_truncate(0o644))
        .map_err(|e| format!("cannot give the archive its mode: {e}"))?;
    let mut out = std::io::BufWriter::new(std::fs::File::from(fd));
    let packed = archive::pack(dir.as_fd(), &mut out, limits).map_err(|r| r.to_string());
    drop(out);
    if packed.is_err() {
        let _ = rustix::fs::unlinkat(&parent, name, rustix::fs::AtFlags::empty());
    }
    packed.map(|_| ())
}

fn unpack(
    archive_path: &Path,
    tree: &Path,
    uid: &OsString,
    gid: &OsString,
    rest: &[OsString],
) -> Result<(), String> {
    let uid: u32 = number(uid, "the user")?;
    let gid: u32 = number(gid, "the group")?;
    let limits = limits(rest)?;
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let fd = rustix::fs::open(archive_path, flags, Mode::empty())
        .map_err(|e| format!("cannot open the archive {}: {e}", archive_path.display()))?;
    let stat = rustix::fs::fstat(&fd).map_err(|e| format!("cannot look at the archive: {e}"))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(format!(
            "the archive {} is not a regular file",
            archive_path.display()
        ));
    }
    let dir = open_dir(tree)?;
    let mut input = std::io::BufReader::new(std::fs::File::from(fd));
    archive::unpack_as(&mut input, dir.as_fd(), limits, Some((uid, gid)))
        .map(|_| ())
        .map_err(|r| r.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_are_read_once_each() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(limits(&[]).unwrap(), DEFAULT);
        let read = limits(&args(&["--max-bytes", "10", "--max-depth", "3"])).unwrap();
        assert_eq!(
            (read.max_bytes, read.max_entries, read.max_depth),
            (10, DEFAULT.max_entries, 3)
        );
        for bad in [
            &["--max-bytes"][..],
            &["--max-bytes", "x"],
            &["--other", "1"],
            &["--max-depth", "1", "--max-depth", "2"],
        ] {
            assert!(limits(&args(bad)).is_err(), "{bad:?}");
        }
    }
}
