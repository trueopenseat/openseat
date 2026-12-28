//! The volumes of the `podman` kind (GX-27): made, looked at, measured and
//! removed by maintenance, as the container's id 0 (the runtime user).
//!
//! A volume is `<directory of the volumes>/<id>`: a directory of the
//! maintenance's own id, of the volume's group, with mode [`MODE`]. Its
//! directory is made with another mode, and gets this one last; a removal
//! first makes a file beside it ([`REMOVING`]). So what a crash left half
//! made or half removed is no volume ([`Found::Else`]), is mounted nowhere,
//! and goes with the next removal. What is half removed keeps its mode, by
//! which openseat-helper knows the volumes whose quota it may change: a full
//! quota can be why the removal does not get on.
//!
//! A volume whose hard quota is still to be set has a file beside it
//! ([`UNCONFIRMED`]), made before the directory, until [`confirm`] removes
//! it: while the file is there the volume is mounted nowhere.
//!
//! Apps write into a volume while it is measured, and what they left in it
//! is what is removed. So, as everywhere in this library, nothing is
//! resolved by a path twice, no link is followed, no file in a volume is
//! opened, and nothing is allocated by a count or a size that content chose
//! without a bound. Nothing here uses `openat2`.

use crate::beneath::{self, OpenError};
use crate::walk::{self, DIR_FLAGS, file_type};
use crate::{Refusal, RefusalKind};
use rustix::fs::{AtFlags, Dir, FileType, Gid, Mode, OFlags, Stat, Uid};
use rustix::io::Errno;
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// The mode of a volume: its owner's and its group's, and what is made in
/// it is of the group too.
pub const MODE: u32 = 0o2770;

/// What the name of a volume that waits for its quota ends with, for the
/// file beside it. No volume has such a name.
pub const UNCONFIRMED: &str = ".unconfirmed";

/// What the name of a volume that is being removed ends with, for the file
/// beside it. No volume has such a name.
pub const REMOVING: &str = ".removing";

/// How deep the directories of a volume may lie in one another to be
/// measured: each is held open.
pub const MAX_MEASURE_DEPTH: usize = 512;

/// How many files with several names a measure keeps in mind, to count each
/// once. A volume with more is not measured.
pub const MAX_MEASURE_LINKED: usize = 1 << 20;

/// How many paths of entries that are not shared a measure names.
pub const MAX_UNSHARED_PATHS: usize = 20;

/// The longest of these paths, in characters.
const MAX_SHOWN_PATH: usize = 1024;

/// The longest answer of a measure as text: the numbers, and each path with
/// at most four bytes a character.
pub const MAX_ANSWER_BYTES: usize = 128 + MAX_UNSHARED_PATHS * (4 * MAX_SHOWN_PATH + 8);

/// What is at a volume's place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    /// The volume, finished.
    Volume,
    Nothing,
    /// The volume, whose hard quota was never confirmed.
    Unconfirmed,
    /// Something else: a link, a file, or a directory of another owner,
    /// group or mode, as one half made or half removed.
    Else,
}

/// What a measure found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Measured {
    /// The disk space of everything in the volume, each file once.
    pub bytes: u64,
    /// Everything but directories, each file once.
    pub files: u64,
    /// Entries the volume's group can neither read nor write.
    pub unshared: u64,
    /// The first of their paths, at most [`MAX_UNSHARED_PATHS`].
    pub unshared_paths: Vec<String>,
}

impl Measured {
    /// The answer as text: the three numbers in a line, then a line for
    /// each path. No path holds a control character.
    pub fn to_text(&self) -> String {
        let mut text = format!("{} {} {}\n", self.bytes, self.files, self.unshared);
        for path in &self.unshared_paths {
            text.push_str(path);
            text.push('\n');
        }
        text
    }

    /// Reads [`Measured::to_text`] back; `None` for anything else.
    pub fn parse(text: &str) -> Option<Measured> {
        let mut lines = text.strip_suffix('\n')?.split('\n');
        let mut numbers = lines.next()?.split(' ').map(|n| n.parse::<u64>().ok());
        let (bytes, files, unshared) = (numbers.next()??, numbers.next()??, numbers.next()??);
        let paths: Vec<String> = lines.map(str::to_owned).collect();
        let right = numbers.next().is_none()
            && paths.len() <= MAX_UNSHARED_PATHS
            && u64::try_from(paths.len()).is_ok_and(|n| n <= unshared)
            && paths.iter().all(|path| {
                !path.is_empty()
                    && path.chars().count() <= MAX_SHOWN_PATH + 3
                    && !path.chars().any(misleads)
            });
        right.then_some(Measured {
            bytes,
            files,
            unshared,
            unshared_paths: paths,
        })
    }
}

/// The file beside `name` that `mark` says: [`UNCONFIRMED`] or [`REMOVING`].
fn beside(name: &OsStr, mark: &str) -> OsString {
    let mut beside = name.to_owned();
    beside.push(mark);
    beside
}

fn stat_at(dir: BorrowedFd<'_>, name: &OsStr) -> io::Result<Option<Stat>> {
    match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Whether `stat` is a volume of `owner` and `group`.
fn is_volume(stat: &Stat, owner: u32, group: u32) -> bool {
    file_type(stat) == FileType::Directory
        && (stat.st_uid, stat.st_gid) == (owner, group)
        && stat.st_mode & 0o7777 == MODE
}

/// Makes the file `mark` beside `name`, on the disk when this returns.
fn put_mark(volumes: BorrowedFd<'_>, name: &OsStr, mark: &str) -> io::Result<()> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = rustix::fs::openat(volumes, beside(name, mark), flags, Mode::from(0o600))?;
    rustix::fs::fsync(&file)?;
    rustix::fs::fsync(volumes)?;
    Ok(())
}

/// Removes the file `mark` beside `name`.
fn drop_mark(volumes: BorrowedFd<'_>, name: &OsStr, mark: &str) -> io::Result<()> {
    match rustix::fs::unlinkat(volumes, beside(name, mark), AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Makes the volume `name` in `volumes`, of `owner` and `group`, empty;
/// `waits` for its quota: not confirmed yet. `Ok(false)` when something is
/// there already, which is left as it is. On a failure what was made is
/// removed again.
pub fn make(
    volumes: BorrowedFd<'_>,
    name: &OsStr,
    owner: u32,
    group: u32,
    waits: bool,
) -> io::Result<bool> {
    if group == u32::MAX {
        return Err(io::Error::other("no group has this number"));
    }
    if stat_at(volumes, name)?.is_some() {
        return Ok(false);
    }
    // Of a removal that ended before it could take this away too.
    drop_mark(volumes, name, REMOVING)?;
    // The mark is on the disk before the directory is, so that no crash
    // leaves the directory without it.
    if waits {
        put_mark(volumes, name, UNCONFIRMED)?;
    } else {
        drop_mark(volumes, name, UNCONFIRMED)?;
    }
    match rustix::fs::mkdirat(volumes, name, Mode::from(0o700)) {
        Ok(()) => {}
        // Another made it since: the mark may be its own by now, and stays.
        Err(Errno::EXIST) => return Ok(false),
        Err(e) => {
            drop_mark(volumes, name, UNCONFIRMED)?;
            return Err(e.into());
        }
    }
    let given = (|| -> io::Result<()> {
        let dir = rustix::fs::openat(volumes, name, DIR_FLAGS, Mode::empty())?;
        rustix::fs::fchown(&dir, Some(Uid::from_raw(owner)), Some(Gid::from_raw(group)))?;
        // Last: the mode makes it a volume.
        rustix::fs::fchmod(&dir, Mode::from_bits_retain(MODE))?;
        if !is_volume(&rustix::fs::fstat(&dir)?, owner, group) {
            return Err(io::Error::other(
                "the file system does not keep the owner, the group and the mode of a volume",
            ));
        }
        rustix::fs::fsync(&dir)?;
        rustix::fs::fsync(volumes)?;
        Ok(())
    })();
    given.map(|()| true).map_err(|e| {
        let undone = rustix::fs::unlinkat(volumes, name, AtFlags::REMOVEDIR)
            .map_err(io::Error::from)
            .and_then(|()| drop_mark(volumes, name, UNCONFIRMED));
        match undone {
            Ok(()) => e,
            Err(left) => io::Error::other(format!("{e}; what was made could not go: {left}")),
        }
    })
}

/// Says that the quota of the volume `name` is set: it can be mounted from
/// now on. A volume that is confirmed already is no error.
pub fn confirm(volumes: BorrowedFd<'_>, name: &OsStr) -> io::Result<()> {
    drop_mark(volumes, name, UNCONFIRMED)?;
    rustix::fs::fsync(volumes)?;
    Ok(())
}

/// What is at the place of the volume `name` in `volumes`.
pub fn look(volumes: BorrowedFd<'_>, name: &OsStr, owner: u32, group: u32) -> io::Result<Found> {
    let Some(stat) = stat_at(volumes, name)? else {
        return Ok(Found::Nothing);
    };
    if !is_volume(&stat, owner, group) || stat_at(volumes, &beside(name, REMOVING))?.is_some() {
        return Ok(Found::Else);
    }
    Ok(match stat_at(volumes, &beside(name, UNCONFIRMED))? {
        Some(_) => Found::Unconfirmed,
        None => Found::Volume,
    })
}

/// Removes the volume `name` with everything in it, or what is left of one,
/// and says whether there was anything. Nothing uses it: the caller sees to
/// that. A removal that was cut off is taken up by the next.
pub fn remove(volumes: BorrowedFd<'_>, name: &OsStr) -> io::Result<bool> {
    let there = stat_at(volumes, name)?;
    if there.is_some() {
        // No volume from now on, whatever comes: by the mark, or by its mode
        // when the disk has no room for the mark. A mount there is not the
        // volume's to change; the removal refuses it.
        if put_mark(volumes, name, REMOVING).is_err() {
            match beneath::open_dir(volumes, name) {
                Ok(dir) => rustix::fs::fchmod(&dir, Mode::from(0o700))?,
                Err(e @ OpenError::System { .. }) => return Err(io::Error::other(e)),
                Err(_) => {}
            }
        }
        walk::remove(volumes, name)?;
    }
    drop_mark(volumes, name, UNCONFIRMED)?;
    drop_mark(volumes, name, REMOVING)?;
    rustix::fs::fsync(volumes)?;
    Ok(there.is_some())
}

/// Whether `c` could change how the text around it is shown: a control
/// character, or one that turns the direction of the text.
fn misleads(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

/// A path in a volume as a measure names it: cut, and without characters
/// that mislead.
fn shown(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut chars = text
        .chars()
        .map(|c| if misleads(c) { '\u{fffd}' } else { c });
    let mut out: String = chars.by_ref().take(MAX_SHOWN_PATH).collect();
    if chars.next().is_some() {
        out.push_str("...");
    }
    out
}

/// Measures everything in the open volume `top` of the group `group`. What
/// goes or changes meanwhile is left out or counted as it was; what is
/// mounted in it is another's. A refusal ([`RefusalKind::Limit`]) says that
/// the volume cannot be measured at all.
pub fn measure(top: OwnedFd, group: u32) -> Result<Measured, Refusal> {
    measure_within(top, group, MAX_MEASURE_LINKED)
}

fn measure_within(top: OwnedFd, group: u32, max_linked: usize) -> Result<Measured, Refusal> {
    let failed = |path: &Path, e: Errno| Refusal {
        entry: shown(path),
        reason: format!("cannot be measured: {e}"),
        kind: RefusalKind::Io,
    };
    // The volume as a whole: a path of that depth says nothing.
    let limit = |reason: String| Refusal {
        entry: String::new(),
        reason,
        kind: RefusalKind::Limit,
    };
    let here = PathBuf::new();
    let device = rustix::fs::fstat(&top)
        .map_err(|e| failed(&here, e))?
        .st_dev;
    let mut measured = Measured::default();
    // Files with several names, by inode: all are on one file system.
    let mut linked = HashSet::new();
    // The open directories from the top down, on the heap: content chooses
    // how deep they go. Each with its path in the volume.
    let mut open = vec![(Dir::new(top).map_err(|e| failed(&here, e))?, here)];
    loop {
        let depth = open.len();
        let Some((dir, path)) = open.last_mut() else {
            return Ok(measured);
        };
        let Some(entry) = dir.read() else {
            open.pop();
            continue;
        };
        let entry = entry.map_err(|e| failed(path, e))?;
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        if name == "." || name == ".." {
            continue;
        }
        let parent = dir.fd().map_err(|e| failed(path, e))?;
        let path = path.join(name);
        let mut stat = match rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => continue,
            Err(e) => return Err(failed(&path, e)),
        };
        if stat.st_dev != device {
            continue;
        }
        let kind = file_type(&stat);
        // A directory is opened before it is counted, so that what is
        // counted is what is walked, and only on this mount.
        let child = if kind == FileType::Directory {
            match beneath::open_dir(parent, name) {
                Ok(child) => {
                    stat = rustix::fs::fstat(&child).map_err(|e| failed(&path, e))?;
                    Some(child)
                }
                Err(OpenError::System { errno, .. }) if errno != Errno::NOENT => {
                    return Err(failed(&path, errno));
                }
                // Gone or swapped since, or a mount.
                Err(_) => continue,
            }
        } else {
            None
        };
        let is_dir = kind == FileType::Directory;
        let several = !is_dir && stat.st_nlink > 1;
        if several && linked.len() >= max_linked && !linked.contains(&stat.st_ino) {
            return Err(limit(format!(
                "the volume has more than {max_linked} files with several names"
            )));
        }
        if !several || linked.insert(stat.st_ino) {
            let blocks = u64::try_from(stat.st_blocks).unwrap_or(0);
            measured.bytes = measured.bytes.saturating_add(blocks.saturating_mul(512));
            measured.files += u64::from(!is_dir);
        }
        // The group's bits where the entry is of the group, else those of
        // everyone else.
        let bits = if stat.st_gid == group {
            stat.st_mode >> 3
        } else {
            stat.st_mode
        };
        if kind != FileType::Symlink && bits & 0o6 == 0 {
            measured.unshared += 1;
            if measured.unshared_paths.len() < MAX_UNSHARED_PATHS {
                measured.unshared_paths.push(shown(&path));
            }
        }
        let Some(child) = child else {
            continue;
        };
        if depth >= MAX_MEASURE_DEPTH {
            return Err(limit(format!(
                "the volume has directories more than {MAX_MEASURE_DEPTH} levels deep in one \
                     another"
            )));
        }
        open.push((Dir::new(child).map_err(|e| failed(&path, e))?, path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The files with several names a measure remembers are bounded: each is
    /// counted once up to the bound, and one more is a refusal.
    #[test]
    fn the_files_with_several_names_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        for file in ["a", "b"] {
            std::fs::write(dir.path().join(file), "x").unwrap();
            for n in 0..3 {
                let name = dir.path().join(format!("{file}{n}"));
                std::fs::hard_link(dir.path().join(file), name).unwrap();
            }
        }
        let open = || OwnedFd::from(std::fs::File::open(dir.path()).unwrap());
        let group = rustix::process::getgid().as_raw();
        assert_eq!(measure_within(open(), group, 2).unwrap().files, 2);
        let refused = measure_within(open(), group, 1).unwrap_err();
        assert_eq!(refused.kind, RefusalKind::Limit);
        assert!(refused.reason.contains("more than 1 files"), "{refused:?}");
    }
}
