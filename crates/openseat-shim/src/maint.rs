//! `shim maint`: the file work of a maintenance container (C90).
//!
//! ```text
//! shim maint empty <tree>
//! shim maint clear <tree> [<uid>]
//! shim maint mkdir <path> <uid> <gid> <mode>
//! shim maint check-dir <path> <uid> <gid> <mode>
//! shim maint owns <path> <uid> <gid> [<name> <uid> <gid>]...
//! shim maint remove <parent> <name>
//! shim maint remove-owned <tree> <uid>
//! shim maint finish-build <tree>
//! shim maint pack <tree> <archive> [--move] [<limits>]
//! shim maint unpack <archive> <tree> <uid> <gid> [--move] [<limits>]
//! shim maint measure <tree> <answer> [<limits>]
//! shim maint make-volume <path> <gid> [--unconfirmed]
//! shim maint confirm-volume <path>
//! shim maint check-volumes <volumes> (<id> <gid>)...
//! shim maint measure-volume <path> <gid> <answer>
//! shim maint remove-volume <path>
//! ```
//!
//! `<limits>` are `--max-bytes <n>`, `--max-entries <n>` and
//! `--max-depth <n>`, each at most once; each left out is [`DEFAULT`]'s.
//! `--move` asks for the rules of a move of a space's data (C142): `pack`
//! also refuses extended attributes and ACLs by name
//! (`openseat_shim::archive::Rules::MOVE`), and `unpack` syncs the tree's
//! file system (`syncfs`) before it answers 0, so that what it made is on
//! the disk before the Hub removes the other copy.
//!
//! `pack` and `unpack` bring what they write to the disk in steps
//! (`openseat_shim::archive::WRITE_STEP`): what waits for the disk counts
//! against the container's memory, and the kernel kills the container when
//! a slow disk lets it fill.
//!
//! The paths are the mounts the Hub gave the container. Each is opened
//! with `O_NOFOLLOW` on its last part; everything beneath it is reached
//! through open directories by the library's rules. The exit status
//! answers: 0 done (for `empty`: the tree has no entry), 1 refused or
//! failed (for `empty`: the tree has an entry), 2 not understood. A
//! refusal names the entry on standard error, one line; a refused `pack`
//! also writes it into `refusal` beside the archive's name (the
//! operation directory), where the Hub reads it, its first field its kind
//! (`content:` or `limit:`). A `pack` whose reading or writing failed for
//! a reason that is not the tree's answers [`PACK_FAULT`] 6, or
//! [`PACK_NO_SPACE`] 7 for a full disk, and writes no refusal (C139(4)).
//! `unpack` answers the same way (C142(5)): a refusal of the archive 1,
//! with `refusal` beside the archive; a fault of its own writing 6; a full
//! disk 7.
//!
//! The checks answer with statuses of their own (C122(7), C127(3)), each
//! said on standard error but 0: [`AS_ASKED`] 0, [`NOTHING`] 3 (there is
//! nothing at the path: a tree that is gone), [`SOMETHING_ELSE`] 4 (not a
//! directory, a link, or another owner or group: another id's tree), and
//! for `check-dir` [`OTHER_MODE`] 5 (the directory of that owner and group,
//! with another mode: its owner may have changed it). 1 stays a failure of
//! the check itself (a parent that cannot be opened, an error of the
//! kernel), never "another id's".
//!
//! `mkdir` makes the directory and gives it its owner and mode; when it
//! cannot give them, it removes the directory it made, so that a failed
//! `mkdir` never leaves a directory of the wrong owner. A directory already
//! there with that owner and group (not a link) is taken, and given the
//! mode again (C127(3)); anything else there is [`SOMETHING_ELSE`].
//! `check-dir` answers whether `<path>` is a directory (not a link) with
//! exactly that owner, group and mode. `owns` answers whether `<path>` is a
//! directory (not a link) of that owner and group, whatever its mode, and
//! each `<name>` in it either not there or a directory of its own owner and
//! group: a run's directory and its `work` and `output` in one container
//! (C127(7)).
//!
//! `empty` only answers whether the tree has an entry. `clear` removes
//! every entry of the tree and leaves the tree: what a runtime directory
//! needs that its owner could not remove (C94). With `<uid>`, it first
//! looks at every entry of the tree and removes nothing unless each is
//! that owner's ([`SOMETHING_ELSE`] otherwise; C127(2)). Like `remove` it
//! removes names only, follows no link and refuses a mount point.
//!
//! `remove-owned` removes each entry of the tree (a run's directory under
//! `data/runs`) that is a directory, not a link, holding a `work` or an
//! `output` that is a directory of `<uid>`: the runs of a space whose
//! records are gone, found by ownership (4.3-F). Every other entry is
//! left; each one removed is named on standard error.
//!
//! `measure` walks the tree by every rule `pack --move` applies and
//! changes nothing (`openseat_shim::archive::measure`): it writes
//! `<bytes> <entries>` (the bytes of its regular files, its entries but
//! the top) into the new file `<answer>`, for the Hub, which checks the
//! free space a move needs before anything stops (4.3-K, C142(3), (6)).
//! The space may still run: an entry that disappears while it is counted
//! is left out. A tree the archive would refuse is answered 1, its refusal
//! written into `refusal` beside `<answer>` as `pack` writes it.
//!
//! The volumes of galaxies (GX-27, `openseat_shim::volume`) belong to this
//! container's own id and to the group `<gid>`. `make-volume` makes one,
//! empty; anything there already is [`SOMETHING_ELSE`] and stays as it is.
//! With `--unconfirmed` it waits for its hard quota: it counts as a volume
//! only once `confirm-volume` said that the quota is set. `check-volumes`
//! looks at up to [`MAX_VOLUMES`] of them and answers 0 when each is there
//! and finished; else, for the first that is not, its place in the list
//! (from 0) added to [`VOLUME_NOTHING`], [`VOLUME_ELSE`] or
//! [`VOLUME_UNCONFIRMED`]. `measure-volume` writes what the volume holds
//! into the new file `<answer>` (`Measured::to_text`) while apps write into
//! it, and answers as `measure` does; [`NOTHING`] and [`SOMETHING_ELSE`]
//! when there is no such volume. `remove-volume` removes the volume with
//! what it holds, or what an earlier removal left of it, and answers
//! [`NOTHING`] when nothing was there.

use openseat_shim::{Limits, archive, volume, walk};
use rustix::fs::{FileType, Gid, Mode, OFlags, Uid};
use std::ffi::{OsStr, OsString};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// The limits of `pack` and `unpack` when none are given.
pub const DEFAULT: Limits = Limits {
    max_bytes: 64 * 1024 * 1024 * 1024,
    max_entries: 1_000_000,
    max_depth: 128,
};

const USAGE: &str = "`maint` takes `empty <tree>`, `clear <tree> [<uid>]`, \
    `mkdir <path> <uid> <gid> <mode>`, `check-dir <path> <uid> <gid> <mode>`, \
    `owns <path> <uid> <gid> [<name> <uid> <gid>]...`, \
    `remove <parent> <name>`, `finish-build <tree>`, `pack <tree> <archive> [--move]` or \
    `unpack <archive> <tree> <uid> <gid> [--move]` or `measure <tree> <answer>`, \
    `make-volume <path> <gid> [--unconfirmed]`, `confirm-volume <path>`, \
    `check-volumes <volumes> (<id> <gid>)...`, `measure-volume <path> <gid> <answer>` or \
    `remove-volume <path>`";

/// Splits `--move` off the front of the options.
fn moving(rest: &[OsString]) -> (bool, &[OsString]) {
    match rest.split_first() {
        Some((first, rest)) if first == "--move" => (true, rest),
        _ => (false, rest),
    }
}

/// A check's answer: there, as asked.
pub const AS_ASKED: u8 = 0;
/// A check's answer: there is nothing at the path.
pub const NOTHING: u8 = 3;
/// A check's answer: something else is there (not a directory, a link,
/// another owner or group, or an entry of another owner).
pub const SOMETHING_ELSE: u8 = 4;
/// `check-dir`'s answer: the directory of that owner and group, with
/// another mode.
pub const OTHER_MODE: u8 = 5;

/// How many volumes `check-volumes` looks at, at most.
pub const MAX_VOLUMES: usize = 8;
/// `check-volumes`: there is nothing at the place of the volume.
pub const VOLUME_NOTHING: u8 = 16;
/// `check-volumes`: what is there is no finished volume of that group.
pub const VOLUME_ELSE: u8 = 32;
/// `check-volumes`: the volume's hard quota was never confirmed.
pub const VOLUME_UNCONFIRMED: u8 = 48;

use openseat_shim::archive::{PACK_FAULT, PACK_NO_SPACE};

/// A check's answer other than [`AS_ASKED`], said on standard error.
fn answer(status: u8, why: impl std::fmt::Display) -> u8 {
    eprintln!("openseat-shim: {why}");
    status
}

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
        (Some("clear"), [tree, uid]) => {
            return match clear_owned(Path::new(tree), uid) {
                Ok(status) => status,
                Err(why) => fail(why),
            };
        }
        (Some("mkdir"), [path, uid, gid, mode]) => {
            return match mkdir(Path::new(path), uid, gid, mode) {
                Ok(status) => status,
                Err(why) => fail(why),
            };
        }
        (Some("check-dir"), [path, uid, gid, mode]) => {
            return match check_dir(Path::new(path), uid, gid, mode) {
                Ok(status) => status,
                Err(why) => fail(why),
            };
        }
        (Some("owns"), [path, uid, gid, children @ ..]) if children.len() % 3 == 0 => {
            return match owns(Path::new(path), uid, gid, children) {
                Ok(status) => status,
                Err(why) => fail(why),
            };
        }
        (Some("remove-owned"), [tree, uid]) => remove_owned(Path::new(tree), uid),
        (Some("remove"), [parent, name]) => open_dir(Path::new(parent))
            .and_then(|dir| walk::remove(dir.as_fd(), name).map_err(|e| e.to_string())),
        (Some("finish-build"), [tree]) => finish_build(Path::new(tree)),
        (Some("pack"), [tree, archive, limits @ ..]) => {
            return match pack(Path::new(tree), Path::new(archive), limits) {
                Ok(()) => 0,
                Err((status, why)) => answer(status, why),
            };
        }
        (Some("unpack"), [archive, tree, uid, gid, limits @ ..]) => {
            return match unpack(Path::new(archive), Path::new(tree), uid, gid, limits) {
                Ok(()) => 0,
                Err((status, why)) => answer(status, why),
            };
        }
        (Some("measure"), [tree, out, limits @ ..]) => {
            return match measure(Path::new(tree), Path::new(out), limits) {
                Ok(()) => 0,
                Err((status, why)) => answer(status, why),
            };
        }
        (Some("make-volume"), [path, gid, rest @ ..])
            if rest.is_empty() || rest == ["--unconfirmed"] =>
        {
            return match make_volume(Path::new(path), gid, !rest.is_empty()) {
                Ok(status) => status,
                Err(why) => fail(why),
            };
        }
        (Some("confirm-volume"), [path]) => {
            parent_of(Path::new(path)).and_then(|(parent, name)| {
                volume::confirm(parent.as_fd(), name).map_err(|e| e.to_string())
            })
        }
        (Some("check-volumes"), [volumes, wanted @ ..])
            if wanted.len() % 2 == 0 && (2..=2 * MAX_VOLUMES).contains(&wanted.len()) =>
        {
            return match check_volumes(Path::new(volumes), wanted) {
                Ok(status) => status,
                Err(why) => fail(why),
            };
        }
        (Some("measure-volume"), [path, gid, out]) => {
            return match measure_volume(Path::new(path), gid, Path::new(out)) {
                Ok(()) => 0,
                Err((status, why)) => answer(status, why),
            };
        }
        (Some("remove-volume"), [path]) => {
            return match parent_of(Path::new(path)).and_then(|(parent, name)| {
                volume::remove(parent.as_fd(), name).map_err(|e| e.to_string())
            }) {
                Ok(true) => 0,
                Ok(false) => NOTHING,
                Err(why) => fail(why),
            };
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

fn mkdir(path: &Path, uid: &OsString, gid: &OsString, mode: &OsString) -> Result<u8, String> {
    let (uid, gid, mode) = ids_and_mode(uid, gid, mode)?;
    let (parent, name) = parent_of(path)?;
    match rustix::fs::mkdirat(&parent, name, Mode::from_bits_truncate(0o700)) {
        Ok(()) => {}
        // There already: taken when it is that owner's directory, and
        // given its mode again (C127(3)).
        Err(rustix::io::Errno::EXIST) => {
            let dir = match rustix::fs::openat(&parent, name, walk_dir_flags(), Mode::empty()) {
                Ok(dir) => dir,
                Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => {
                    return Ok(answer(
                        SOMETHING_ELSE,
                        format_args!("{} is there and is not a directory", path.display()),
                    ));
                }
                Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
            };
            let stat = rustix::fs::fstat(&dir)
                .map_err(|e| format!("cannot look at {}: {e}", path.display()))?;
            if (stat.st_uid, stat.st_gid) != (uid, gid) {
                return Ok(answer(
                    SOMETHING_ELSE,
                    format_args!(
                        "{} is there and is {}:{}, not {uid}:{gid}",
                        path.display(),
                        stat.st_uid,
                        stat.st_gid
                    ),
                ));
            }
            rustix::fs::fchmod(&dir, Mode::from_bits_truncate(mode))
                .map_err(|e| format!("cannot give {} its mode: {e}", path.display()))?;
            return Ok(AS_ASKED);
        }
        Err(e) => return Err(format!("cannot make {}: {e}", path.display())),
    }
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
    Ok(AS_ASKED)
}

/// What is at `name` in `parent`, not following a link: `Ok(None)` when
/// nothing is there.
fn look(parent: &OwnedFd, name: &OsStr, path: &Path) -> Result<Option<rustix::fs::Stat>, String> {
    match rustix::fs::statat(parent, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(e) => Err(format!("cannot look at {}: {e}", path.display())),
    }
}

/// Whether `stat` is a directory of `uid` and `gid`: `None` yes, or why
/// not.
fn not_owned(stat: &rustix::fs::Stat, uid: u32, gid: u32, path: &Path) -> Option<String> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
        return Some(format!("{} is not a directory", path.display()));
    }
    ((stat.st_uid, stat.st_gid) != (uid, gid)).then(|| {
        format!(
            "{} is {}:{}, not {uid}:{gid}",
            path.display(),
            stat.st_uid,
            stat.st_gid
        )
    })
}

/// `check-dir`: one of the checks' statuses, or `Err` when the check
/// itself failed.
fn check_dir(path: &Path, uid: &OsString, gid: &OsString, mode: &OsString) -> Result<u8, String> {
    let (uid, gid, mode) = ids_and_mode(uid, gid, mode)?;
    let (parent, name) = parent_of(path)?;
    let Some(stat) = look(&parent, name, path)? else {
        return Ok(answer(
            NOTHING,
            format_args!("there is nothing at {}", path.display()),
        ));
    };
    if let Some(why) = not_owned(&stat, uid, gid, path) {
        return Ok(answer(SOMETHING_ELSE, why));
    }
    let found = stat.st_mode & 0o7777;
    if found != mode {
        return Ok(answer(
            OTHER_MODE,
            format_args!("{} has mode {found:04o}, not {mode:04o}", path.display()),
        ));
    }
    Ok(AS_ASKED)
}

/// `owns`: `path` a directory of `uid` and `gid` whatever its mode, and
/// each of `children` (name, uid, gid) not there or a directory of its own
/// owner and group.
fn owns(path: &Path, uid: &OsString, gid: &OsString, children: &[OsString]) -> Result<u8, String> {
    let uid: u32 = number(uid, "the user")?;
    let gid: u32 = number(gid, "the group")?;
    let mut wanted = Vec::new();
    for child in children.chunks(3) {
        let name = &child[0];
        if name.is_empty() || name.as_encoded_bytes().contains(&b'/') || name == "." || name == ".."
        {
            return Err(format!("`{}` is not one name", name.to_string_lossy()));
        }
        wanted.push((
            name,
            number::<u32>(&child[1], "the user")?,
            number::<u32>(&child[2], "the group")?,
        ));
    }
    let (parent, name) = parent_of(path)?;
    let Some(stat) = look(&parent, name, path)? else {
        return Ok(answer(
            NOTHING,
            format_args!("there is nothing at {}", path.display()),
        ));
    };
    if let Some(why) = not_owned(&stat, uid, gid, path) {
        return Ok(answer(SOMETHING_ELSE, why));
    }
    let dir = open_dir(path)?;
    let opened =
        rustix::fs::fstat(&dir).map_err(|e| format!("cannot look at {}: {e}", path.display()))?;
    if (opened.st_dev, opened.st_ino) != (stat.st_dev, stat.st_ino) {
        return Err(format!("{} changed while it was looked at", path.display()));
    }
    for (child, uid, gid) in wanted {
        let at = path.join(child);
        if let Some(stat) = look(&dir, child, &at)?
            && let Some(why) = not_owned(&stat, uid, gid, &at)
        {
            return Ok(answer(SOMETHING_ELSE, why));
        }
    }
    Ok(AS_ASKED)
}

/// `clear <tree> <uid>`: every entry of the tree is first looked at, and
/// nothing is removed unless each is `uid`'s (C127(2)).
fn clear_owned(tree: &Path, uid: &OsString) -> Result<u8, String> {
    let uid: u32 = number(uid, "the user")?;
    let dir = open_dir(tree)?;
    let listed = rustix::fs::openat(&dir, ".", walk_dir_flags(), Mode::empty())
        .map_err(|e| format!("cannot list {}: {e}", tree.display()))?;
    let mut entries = rustix::fs::Dir::read_from(&listed)
        .map_err(|e| format!("cannot list {}: {e}", tree.display()))?;
    while let Some(entry) = entries.read() {
        let entry = entry.map_err(|e| format!("cannot list {}: {e}", tree.display()))?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let name = OsStr::from_bytes(name);
        let at = tree.join(name);
        if let Some(stat) = look(&dir, name, &at)?
            && stat.st_uid != uid
        {
            return Ok(answer(
                SOMETHING_ELSE,
                format_args!(
                    "{} belongs to {}, not {uid}; nothing was removed",
                    at.display(),
                    stat.st_uid
                ),
            ));
        }
    }
    walk::empty_dir(dir.as_fd()).map_err(|e| e.to_string())?;
    Ok(AS_ASKED)
}

/// `remove-owned <tree> <uid>`: each entry whose `work` or `output` is a
/// directory of `uid` is removed, the others are left.
fn remove_owned(tree: &Path, uid: &OsString) -> Result<(), String> {
    let uid: u32 = number(uid, "the user")?;
    let dir = open_dir(tree)?;
    let listed = rustix::fs::openat(&dir, ".", walk_dir_flags(), Mode::empty())
        .map_err(|e| format!("cannot list {}: {e}", tree.display()))?;
    let mut entries = rustix::fs::Dir::read_from(&listed)
        .map_err(|e| format!("cannot list {}: {e}", tree.display()))?;
    let mut owned = Vec::new();
    while let Some(entry) = entries.read() {
        let entry = entry.map_err(|e| format!("cannot list {}: {e}", tree.display()))?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let name = OsStr::from_bytes(name).to_owned();
        let at = tree.join(&name);
        let Some(stat) = look(&dir, &name, &at)? else {
            continue;
        };
        if FileType::from_raw_mode(stat.st_mode) != FileType::Directory {
            continue;
        }
        let run = match rustix::fs::openat(&dir, &name, walk_dir_flags(), Mode::empty()) {
            Ok(run) => run,
            Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => continue,
            Err(e) => return Err(format!("cannot open {}: {e}", at.display())),
        };
        let mut its = false;
        for child in ["work", "output"] {
            if let Some(stat) = look(&run, OsStr::new(child), &at.join(child))?
                && FileType::from_raw_mode(stat.st_mode) == FileType::Directory
                && stat.st_uid == uid
            {
                its = true;
            }
        }
        if its {
            owned.push(name);
        }
    }
    for name in owned {
        walk::remove(dir.as_fd(), &name).map_err(|e| e.to_string())?;
        eprintln!(
            "openseat-shim: removed {}, which held a tree of {uid}",
            tree.join(&name).display()
        );
    }
    Ok(())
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

/// Packs the tree into the archive. A refusal of the tree (its content or
/// a limit) is answered 1 and written beside the archive as `refusal`,
/// its first field the kind (`content:` or `limit:`), for the Hub
/// (C139(4)); a fault of reading or writing is answered [`PACK_FAULT`],
/// and a full disk [`PACK_NO_SPACE`], with no refusal.
fn pack(tree: &Path, archive_path: &Path, rest: &[OsString]) -> Result<(), (u8, String)> {
    use openseat_shim::RefusalKind;
    let failed = |why: String| (1, why);
    let (moving, rest) = moving(rest);
    let limits = limits(rest).map_err(failed)?;
    let dir = open_dir(tree).map_err(failed)?;
    let (parent, name) = parent_of(archive_path).map_err(failed)?;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd =
        rustix::fs::openat(&parent, name, flags, Mode::from_bits_truncate(0o644)).map_err(|e| {
            let status = match RefusalKind::of_errno(e) {
                RefusalKind::NoSpace => PACK_NO_SPACE,
                _ => PACK_FAULT,
            };
            (
                status,
                format!("cannot make the archive {}: {e}", archive_path.display()),
            )
        })?;
    rustix::fs::fchmod(&fd, Mode::from_bits_truncate(0o644))
        .map_err(|e| (PACK_FAULT, format!("cannot give the archive its mode: {e}")))?;
    // In steps, as the memory of the container is bounded.
    let file = archive::Stepwise::new(std::fs::File::from(fd), archive::to_disk);
    let mut out = std::io::BufWriter::new(file);
    let rules = if moving {
        archive::Rules::MOVE
    } else {
        archive::Rules::TREE
    };
    let packed = archive::pack_by(dir.as_fd(), &mut out, limits, rules);
    drop(out);
    let Err(refusal) = packed else {
        return Ok(());
    };
    let _ = rustix::fs::unlinkat(&parent, name, rustix::fs::AtFlags::empty());
    let field = match refusal.kind {
        RefusalKind::Content => archive::REFUSED_CONTENT,
        RefusalKind::Limit => archive::REFUSED_LIMIT,
        RefusalKind::Io => return Err((PACK_FAULT, refusal.to_string())),
        RefusalKind::NoSpace => return Err((PACK_NO_SPACE, refusal.to_string())),
    };
    // Beside the archive, for the Hub: maintenance has no log.
    write_refusal(&parent, field, &refusal);
    Err((1, refusal.to_string()))
}

/// Writes a refusal of the tree into [`archive::REFUSAL`] in `parent`, its
/// first field `field`, for the Hub: maintenance has no log.
fn write_refusal(parent: &OwnedFd, field: &str, refusal: &openseat_shim::Refusal) {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    if let Ok(fd) = rustix::fs::openat(
        parent,
        archive::REFUSAL,
        flags,
        Mode::from_bits_truncate(0o644),
    ) {
        let _ = rustix::fs::fchmod(&fd, Mode::from_bits_truncate(0o644));
        let line: String = format!("{field}{refusal}")
            .chars()
            .take(archive::REFUSAL_MAX)
            .collect();
        let _ = std::io::Write::write_all(&mut std::fs::File::from(fd), line.as_bytes());
    }
}

/// Measures the tree by the archive's rules, changing nothing, and writes
/// `<bytes> <entries>` into the new file `answer`. A refusal of the tree is
/// answered 1 and written beside `answer`, as [`pack`] writes it; a fault
/// of reading or writing is answered [`PACK_FAULT`] or [`PACK_NO_SPACE`].
fn measure(tree: &Path, answer_path: &Path, rest: &[OsString]) -> Result<(), (u8, String)> {
    use openseat_shim::RefusalKind;
    let failed = |why: String| (1, why);
    let limits = limits(rest).map_err(failed)?;
    let dir = open_dir(tree).map_err(failed)?;
    let (parent, name) = parent_of(answer_path).map_err(failed)?;
    let summary = match archive::measure(dir.as_fd(), limits) {
        Ok(summary) => summary,
        Err(refusal) => {
            let field = match refusal.kind {
                RefusalKind::Content => archive::REFUSED_CONTENT,
                RefusalKind::Limit => archive::REFUSED_LIMIT,
                RefusalKind::Io => return Err((PACK_FAULT, refusal.to_string())),
                RefusalKind::NoSpace => return Err((PACK_NO_SPACE, refusal.to_string())),
            };
            write_refusal(&parent, field, &refusal);
            return Err((1, refusal.to_string()));
        }
    };
    let line = format!("{} {}\n", summary.bytes, summary.entries);
    write_answer(&parent, name, answer_path, &line)
}

/// Writes the answer of a measure into the new file `name` in `parent`.
fn write_answer(
    parent: &OwnedFd,
    name: &OsStr,
    path: &Path,
    text: &str,
) -> Result<(), (u8, String)> {
    use openseat_shim::RefusalKind;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fault = |e: rustix::io::Errno| {
        let status = match RefusalKind::of_errno(e) {
            RefusalKind::NoSpace => PACK_NO_SPACE,
            _ => PACK_FAULT,
        };
        (
            status,
            format!("cannot write the answer {}: {e}", path.display()),
        )
    };
    let fd =
        rustix::fs::openat(parent, name, flags, Mode::from_bits_truncate(0o644)).map_err(fault)?;
    rustix::fs::fchmod(&fd, Mode::from_bits_truncate(0o644)).map_err(fault)?;
    std::io::Write::write_all(&mut std::fs::File::from(fd), text.as_bytes()).map_err(|e| {
        (
            PACK_FAULT,
            format!("cannot write the answer {}: {e}", path.display()),
        )
    })
}

/// This container's own id, which every volume belongs to.
fn own_id() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn make_volume(path: &Path, gid: &OsString, unconfirmed: bool) -> Result<u8, String> {
    let gid: u32 = number(gid, "the group")?;
    let (parent, name) = parent_of(path)?;
    match volume::make(parent.as_fd(), name, own_id(), gid, unconfirmed) {
        Ok(true) => Ok(AS_ASKED),
        Ok(false) => Ok(answer(
            SOMETHING_ELSE,
            format_args!("something is at {} already", path.display()),
        )),
        Err(e) => Err(format!("cannot make the volume {}: {e}", path.display())),
    }
}

fn check_volumes(volumes: &Path, wanted: &[OsString]) -> Result<u8, String> {
    let dir = open_dir(volumes)?;
    for (at, pair) in (0u8..).zip(wanted.chunks_exact(2)) {
        let gid: u32 = number(&pair[1], "the group")?;
        let path = volumes.join(&pair[0]);
        let (base, why) = match volume::look(dir.as_fd(), &pair[0], own_id(), gid)
            .map_err(|e| format!("cannot look at {}: {e}", path.display()))?
        {
            volume::Found::Volume => continue,
            volume::Found::Nothing => (VOLUME_NOTHING, "nothing is there"),
            volume::Found::Else => (VOLUME_ELSE, "it is no finished volume of that group"),
            volume::Found::Unconfirmed => (VOLUME_UNCONFIRMED, "its quota was never confirmed"),
        };
        return Ok(answer(base + at, format_args!("{}: {why}", path.display())));
    }
    Ok(AS_ASKED)
}

fn measure_volume(path: &Path, gid: &OsString, answer_path: &Path) -> Result<(), (u8, String)> {
    use openseat_shim::RefusalKind;
    let failed = |why: String| (1, why);
    let gid: u32 = number(gid, "the group").map_err(failed)?;
    let (volumes, name) = parent_of(path).map_err(failed)?;
    let (parent, answer_name) = parent_of(answer_path).map_err(failed)?;
    let none = |status, why: &str| (status, format!("{}: {why}", path.display()));
    let look = |e: String| failed(format!("cannot look at {}: {e}", path.display()));
    match volume::look(volumes.as_fd(), name, own_id(), gid).map_err(|e| look(e.to_string()))? {
        volume::Found::Volume | volume::Found::Unconfirmed => {}
        volume::Found::Nothing => return Err(none(NOTHING, "there is no volume")),
        volume::Found::Else => return Err(none(SOMETHING_ELSE, "it is no volume of that group")),
    }
    let dir = rustix::fs::openat(&volumes, name, walk_dir_flags(), Mode::empty())
        .map_err(|e| look(e.to_string()))?;
    match volume::measure(dir, gid) {
        Ok(measured) => write_answer(&parent, answer_name, answer_path, &measured.to_text()),
        Err(refusal) => match refusal.kind {
            RefusalKind::Io => Err((PACK_FAULT, refusal.to_string())),
            RefusalKind::NoSpace => Err((PACK_NO_SPACE, refusal.to_string())),
            RefusalKind::Content | RefusalKind::Limit => {
                write_refusal(&parent, archive::REFUSED_LIMIT, &refusal);
                Err((1, refusal.to_string()))
            }
        },
    }
}

/// Unpacks the archive into the tree, giving every entry to `<uid>` and
/// `<gid>`. A refusal of the archive is answered 1 and written beside the
/// archive as `refusal`, as `pack` writes one; a fault of this side's
/// writing is [`PACK_FAULT`], a full disk [`PACK_NO_SPACE`] (C142(5)).
/// With `--move`, the tree's file system is synced before it answers 0.
fn unpack(
    archive_path: &Path,
    tree: &Path,
    uid: &OsString,
    gid: &OsString,
    rest: &[OsString],
) -> Result<(), (u8, String)> {
    use openseat_shim::RefusalKind;
    let failed = |why: String| (1, why);
    let uid: u32 = number(uid, "the user").map_err(failed)?;
    let gid: u32 = number(gid, "the group").map_err(failed)?;
    let (moving, rest) = moving(rest);
    let limits = limits(rest).map_err(failed)?;
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let fd = rustix::fs::open(archive_path, flags, Mode::empty()).map_err(|e| {
        failed(format!(
            "cannot open the archive {}: {e}",
            archive_path.display()
        ))
    })?;
    let stat =
        rustix::fs::fstat(&fd).map_err(|e| failed(format!("cannot look at the archive: {e}")))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(failed(format!(
            "the archive {} is not a regular file",
            archive_path.display()
        )));
    }
    let dir = open_dir(tree).map_err(failed)?;
    let mut input = std::io::BufReader::new(std::fs::File::from(fd));
    if let Err(refusal) = archive::unpack_by(
        &mut input,
        dir.as_fd(),
        limits,
        Some((uid, gid)),
        &mut archive::to_disk,
    ) {
        let field = match refusal.kind {
            RefusalKind::Content => archive::REFUSED_CONTENT,
            RefusalKind::Limit => archive::REFUSED_LIMIT,
            RefusalKind::Io => return Err((PACK_FAULT, refusal.to_string())),
            RefusalKind::NoSpace => return Err((PACK_NO_SPACE, refusal.to_string())),
        };
        if let Ok((parent, _)) = parent_of(archive_path) {
            write_refusal(&parent, field, &refusal);
        }
        return Err((1, refusal.to_string()));
    }
    if moving {
        rustix::fs::syncfs(&dir).map_err(|e| {
            let status = match RefusalKind::of_errno(e) {
                RefusalKind::NoSpace => PACK_NO_SPACE,
                _ => PACK_FAULT,
            };
            (
                status,
                format!("cannot sync what was unpacked into {}: {e}", tree.display()),
            )
        })?;
    }
    Ok(())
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
