//! Makes a build's own files newer than the `target` directory it took.
//!
//! Cargo takes a package of the project as compiled when none of its files is
//! newer than what it noted in `target`. But a build copies its project before
//! it takes the directory, another build of the same slot may have compiled
//! other files in between, and the clock may have been set back, or be that of
//! another node. Cargo would then give the earlier build's program for this
//! one's. So every file of the project gets one time that is later than that of
//! anything in the directory.
//!
//! A build script that names no files runs again when the newest time of its
//! crate is another one than last time. It does here in any case, because
//! `build.rs` is newer than what was compiled of it.
//!
//! What Cargo judges otherwise needs nothing. The crates of a registry and the
//! vendored ones are known by their checksums and have one fixed time. A git
//! source is known by its commit, which is also in the path of its files. The
//! digest of the vendored files is in the name of the slot.

use super::JobTarget;
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags};
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How far in the future a file of a `target` directory may be. More than the
/// clocks of two nodes ever differ by; a build script can set any time.
const MOST_AHEAD: Duration = Duration::from_secs(24 * 60 * 60);

/// What is in a `target` directory: its bytes on the disk, and the time of the
/// newest entry.
struct Held {
    bytes: u64,
    newest: SystemTime,
}

impl JobTarget {
    /// Makes the project in `build_dir` newer than the `target` directory there,
    /// which was taken for it, and gives the size of that one. To be called
    /// while all of it is the Hub's. After an error Cargo must not see the
    /// directory.
    pub fn make_ready(&self, build_dir: &Path) -> Result<u64, String> {
        let held = look(&build_dir.join("target"))
            .map_err(|e| format!("it cannot be read ({})", e.kind()))?;
        let now = SystemTime::now();
        if held.newest > now + MOST_AHEAD {
            return Err("it has files from the future".to_owned());
        }
        let floor = held.newest.max(now);
        let time = later(floor).ok_or("its times cannot be read")?;
        set_times(
            &build_dir.join("project"),
            time,
            floor,
            self.fixed.as_deref(),
        )
        .map_err(|e| format!("the project cannot be made newer ({})", e.kind()))?;
        Ok(held.bytes)
    }
}

/// The whole second after `floor`, which every file system can keep.
fn later(floor: SystemTime) -> Option<SystemTime> {
    let second = floor.duration_since(UNIX_EPOCH).ok()?.as_secs() + 1;
    Some(UNIX_EPOCH + Duration::from_secs(second))
}

/// Walks a tree of the Hub's own files that hostile code made: by handles, and
/// no link is followed.
fn look(dir: &Path) -> io::Result<Held> {
    let top = open_dir(rustix::fs::CWD, dir.as_os_str())?;
    let mut held = Held {
        bytes: 0,
        newest: UNIX_EPOCH,
    };
    note(&mut held, &rustix::fs::fstat(&top)?);
    // What the directory itself takes is not of the kept one's size.
    held.bytes = 0;
    look_in(&top, &mut held)?;
    Ok(held)
}

fn open_dir(parent: impl std::os::fd::AsFd, name: &OsStr) -> io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    Ok(rustix::fs::openat(parent, name, flags, Mode::empty())?)
}

fn look_in(dir: &OwnedFd, held: &mut Held) -> io::Result<()> {
    let mut names = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            names.push(OsString::from_vec(name.to_vec()));
        }
    }
    for name in names {
        let stat = rustix::fs::statat(dir, &name, AtFlags::SYMLINK_NOFOLLOW)?;
        note(held, &stat);
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            look_in(&open_dir(dir, &name)?, held)?;
        }
    }
    Ok(())
}

fn note(held: &mut Held, stat: &rustix::fs::Stat) {
    let blocks = u64::try_from(stat.st_blocks).unwrap_or(0);
    held.bytes = held.bytes.saturating_add(blocks.saturating_mul(512));
    // A time before 1970 is older than everything.
    if let Ok(seconds) = u64::try_from(stat.st_mtime) {
        let nanos = u32::try_from(stat.st_mtime_nsec).unwrap_or(0);
        let time = UNIX_EPOCH.checked_add(Duration::new(seconds, nanos));
        // What cannot be said is the far future.
        let far = SystemTime::now() + 2 * MOST_AHEAD;
        held.newest = held.newest.max(time.unwrap_or(far));
    }
}

/// Gives everything in `path` and then `path` itself this time, but for the
/// tree `but`. Fails when a file did not become newer than `floor`.
fn set_times(
    path: &Path,
    time: SystemTime,
    floor: SystemTime,
    but: Option<&Path>,
) -> io::Result<()> {
    if Some(path) == but {
        return Ok(());
    }
    if std::fs::symlink_metadata(path)?.is_dir() {
        for entry in std::fs::read_dir(path)? {
            set_times(&entry?.path(), time, floor, but)?;
        }
    }
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)?;
    file.set_modified(time)?;
    if file.metadata()?.modified()? <= floor {
        return Err(io::Error::other("the file system keeps no such time"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::Flag;
    use openseat_types::id::SpaceId;
    use std::path::PathBuf;

    fn target(fixed: Option<PathBuf>) -> JobTarget {
        JobTarget {
            space: SpaceId::new(),
            slot: String::new(),
            generation: 1,
            own: Default::default(),
            log_from: 0,
            fixed,
            taken: Flag::default(),
            spoiled: Flag::default(),
        }
    }

    fn set(path: &Path, time: SystemTime) {
        let file = std::fs::File::open(path).unwrap();
        file.set_modified(time).unwrap();
    }

    fn time_of(path: &Path) -> SystemTime {
        std::fs::metadata(path).unwrap().modified().unwrap()
    }

    fn scratch() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for file in ["project/src/main.rs", "project/v/w/a", "target/x/y", "out"] {
            let path = dir.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
        dir
    }

    #[test]
    fn the_project_is_newer_than_the_target_it_took_and_than_now() {
        let dir = scratch();
        let at = |name: &str| dir.path().join(name);
        let now = SystemTime::now();
        let old = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        set(&at("project/v/w/a"), old);
        set(&at("project/v/w"), old);
        // Not followed: what it leads to is in the far future.
        set(&at("out"), now + 50 * MOST_AHEAD);
        std::os::unix::fs::symlink(at("out"), at("target/x/link")).unwrap();
        let mut seen = Vec::new();
        for newest in [now + Duration::from_secs(3600), old] {
            set(&at("target/x/y"), newest);
            let bytes = target(Some(at("project/v/w")))
                .make_ready(dir.path())
                .unwrap();
            assert!(bytes > 0);
            let time = time_of(&at("project"));
            assert!(time > newest && time > now, "{newest:?}");
            for path in ["project/src/main.rs", "project/src", "project/v"] {
                assert_eq!(time_of(&at(path)), time, "{path}");
            }
            for path in ["project/v/w/a", "project/v/w"] {
                assert_eq!(time_of(&at(path)), old, "{path}");
            }
            assert_eq!(time_of(&at("target/x/y")), newest);
            seen.push(time);
        }
        assert!(seen[1] < seen[0]);
    }

    #[test]
    fn a_target_from_the_far_future_is_not_used() {
        let dir = scratch();
        let before = time_of(&dir.path().join("project/src/main.rs"));
        let far = SystemTime::now() + 2 * MOST_AHEAD;
        set(&dir.path().join("target/x/y"), far);
        let why = target(None).make_ready(dir.path()).unwrap_err();
        assert!(why.contains("future"), "{why}");
        assert_eq!(time_of(&dir.path().join("project/src/main.rs")), before);
    }
}
