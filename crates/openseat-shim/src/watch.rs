//! The watch of a run's trees while it runs (C140(2)).
//!
//! The shim in a run's container measures each tree it was given to
//! watch (`--watch <bytes>:<entries>:<path>`, the run's work copy and its
//! output on the `podman` kind) every [`WATCH_EVERY`]: the bytes of its
//! regular files and the number of its entries. Past either limit it ends
//! the workload as at its deadline (`TERM`, then `KILL`), and exits with
//! [`TREE_LIMIT_STATUS`], from which the Hub records the run with the
//! limit's reason, not as a failure of the content.
//!
//! A watch is not a bound: between two measurements a run can write more
//! than its limit. The measurement itself is bounded: it stops counting
//! as soon as a limit is passed, and goes no deeper than
//! [`crate::DEPTH_CEILING`] levels (a tree deeper than that is over its
//! limit). Nothing is followed: every directory is opened relative to its
//! parent without following a link, and an entry is looked at with
//! `statat(AT_SYMLINK_NOFOLLOW)`. An entry that goes away while it is
//! measured is not counted. A directory that cannot be read (the workload
//! took its own permission away) cannot be measured, and is over the
//! limit too: it would hide what it holds.

use crate::DEPTH_CEILING;
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags};
use rustix::io::Errno;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::PathBuf;
use std::time::Duration;

/// How often a run's trees are measured (C140(2)).
pub const WATCH_EVERY: Duration = Duration::from_secs(5);

/// The status the shim exits with when it ended the workload because a
/// watched tree passed its limit. A workload that exits with it by itself
/// is read the same way: the Hub cannot tell the two apart, and the
/// reading blames the run's own trees, which the workload chose.
pub const TREE_LIMIT_STATUS: u8 = 251;

/// The most trees one shim watches.
pub const MAX_WATCHED: usize = 4;

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);

/// One tree to watch, and its limits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Watched {
    /// Bytes of regular files, in all.
    pub max_bytes: u64,
    /// Entries of every kind, the top not counted.
    pub max_entries: u64,
    /// An absolute path.
    pub path: PathBuf,
}

impl Watched {
    /// Reads `<bytes>:<entries>:<absolute path>`.
    pub fn parse(text: &str) -> Result<Watched, String> {
        let mut parts = text.splitn(3, ':');
        let (Some(bytes), Some(entries), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err("`--watch` is `<bytes>:<entries>:<absolute path>`".to_owned());
        };
        let number = |t: &str| t.parse::<u64>().ok().filter(|n| *n > 0);
        let (Some(max_bytes), Some(max_entries)) = (number(bytes), number(entries)) else {
            return Err("`--watch` limits are numbers above zero".to_owned());
        };
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err("`--watch` names an absolute path".to_owned());
        }
        Ok(Watched {
            max_bytes,
            max_entries,
            path,
        })
    }

    /// The option's text, as [`Watched::parse`] reads it.
    pub fn to_arg(&self) -> String {
        format!(
            "{}:{}:{}",
            self.max_bytes,
            self.max_entries,
            self.path.display()
        )
    }
}

/// What a measurement found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Measured {
    /// Within the limits, with what was counted.
    Within { bytes: u64, entries: u64 },
    /// Past a limit, or not measurable: why. Counting stopped there.
    Over(String),
}

/// Measures the tree at `watched.path`. A tree that is not there holds
/// nothing.
pub fn measure(watched: &Watched) -> Measured {
    let shown = watched.path.display();
    let top = match rustix::fs::open(&watched.path, DIR_FLAGS, Mode::empty()) {
        Ok(top) => top,
        Err(Errno::NOENT) => {
            return Measured::Within {
                bytes: 0,
                entries: 0,
            };
        }
        Err(e) => return Measured::Over(format!("`{shown}` cannot be measured: {e}")),
    };
    let mut count = Count {
        watched,
        bytes: 0,
        entries: 0,
    };
    match count.directory(top.as_fd(), 1) {
        Ok(()) => Measured::Within {
            bytes: count.bytes,
            entries: count.entries,
        },
        Err(why) => Measured::Over(format!("`{shown}`: {why}")),
    }
}

struct Count<'a> {
    watched: &'a Watched,
    bytes: u64,
    entries: u64,
}

impl Count<'_> {
    fn directory(&mut self, dir: BorrowedFd<'_>, level: u32) -> Result<(), String> {
        let names = Dir::read_from(dir).map_err(|e| format!("a directory cannot be read: {e}"))?;
        for entry in names {
            let entry = entry.map_err(|e| format!("a directory cannot be read: {e}"))?;
            let name = entry.file_name();
            if name.to_bytes() == b"." || name.to_bytes() == b".." {
                continue;
            }
            self.entries += 1;
            if self.entries > self.watched.max_entries {
                return Err(format!(
                    "more than {} entries, its limit",
                    self.watched.max_entries
                ));
            }
            let stat = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                // Gone meanwhile: not counted.
                Err(Errno::NOENT) => continue,
                Err(e) => return Err(format!("an entry cannot be looked at: {e}")),
            };
            match FileType::from_raw_mode(stat.st_mode) {
                FileType::RegularFile => {
                    let size = u64::try_from(stat.st_size).unwrap_or(0);
                    self.bytes = self.bytes.saturating_add(size);
                    if self.bytes > self.watched.max_bytes {
                        return Err(format!(
                            "more than {} bytes, its limit",
                            self.watched.max_bytes
                        ));
                    }
                }
                FileType::Directory => {
                    if level >= DEPTH_CEILING {
                        return Err(format!("deeper than {DEPTH_CEILING} levels"));
                    }
                    let sub = match rustix::fs::openat(dir, name, DIR_FLAGS, Mode::empty()) {
                        Ok(sub) => sub,
                        Err(Errno::NOENT) => continue,
                        Err(e) => return Err(format!("a directory cannot be read: {e}")),
                    };
                    self.directory(sub.as_fd(), level + 1)?;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    fn watched(path: &Path, max_bytes: u64, max_entries: u64) -> Watched {
        Watched {
            max_bytes,
            max_entries,
            path: path.to_path_buf(),
        }
    }

    #[test]
    fn a_watch_is_read_from_its_option() {
        let read = Watched::parse("100:7:/r/out").unwrap();
        assert_eq!(read, watched(Path::new("/r/out"), 100, 7));
        assert_eq!(Watched::parse(&read.to_arg()).unwrap(), read);
        // A path with a colon is kept whole.
        assert_eq!(Watched::parse("1:1:/a:b").unwrap().path, Path::new("/a:b"));
        for bad in ["", "1:1", "0:1:/x", "1:0:/x", "x:1:/x", "1:1:rel"] {
            assert!(Watched::parse(bad).is_err(), "{bad}");
        }
    }

    /// Size and entries are counted below every level, links are counted
    /// and never followed, and counting stops past a limit.
    #[test]
    fn a_tree_is_measured_by_its_bytes_and_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join("out");
        std::fs::create_dir_all(top.join("a/b")).unwrap();
        std::fs::write(top.join("one"), [0u8; 10]).unwrap();
        std::fs::write(top.join("a/b/two"), [0u8; 20]).unwrap();
        // A link to something large outside is one entry of no bytes.
        let outside = tmp.path().join("large");
        std::fs::write(&outside, vec![0u8; 4096]).unwrap();
        std::os::unix::fs::symlink(&outside, top.join("link")).unwrap();
        assert_eq!(
            measure(&watched(&top, 1000, 100)),
            Measured::Within {
                bytes: 30,
                entries: 5
            }
        );
        // Past its bytes.
        let over = measure(&watched(&top, 29, 100));
        assert!(
            matches!(&over, Measured::Over(why) if why.contains("more than 29 bytes")),
            "{over:?}"
        );
        // Past its entries.
        let over = measure(&watched(&top, 1000, 4));
        assert!(
            matches!(&over, Measured::Over(why) if why.contains("more than 4 entries")),
            "{over:?}"
        );
        // Not there: nothing.
        assert_eq!(
            measure(&watched(&tmp.path().join("none"), 1, 1)),
            Measured::Within {
                bytes: 0,
                entries: 0
            }
        );
    }

    /// The count stops once a limit is passed: a tree of many entries is
    /// not read to its end.
    #[test]
    fn counting_stops_past_a_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join("out");
        std::fs::create_dir(&top).unwrap();
        for n in 0..50 {
            std::fs::create_dir(top.join(format!("d{n}"))).unwrap();
        }
        // A directory it cannot read is reached only if counting goes on:
        // it is the one the directory lists last, whatever order that is.
        let hidden = std::fs::read_dir(&top)
            .unwrap()
            .last()
            .unwrap()
            .unwrap()
            .path();
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o000)).unwrap();
        let hidden_counts = rustix::fs::open(&hidden, DIR_FLAGS, Mode::empty()).is_err();
        let over = measure(&watched(&top, 1000, 3));
        assert!(
            matches!(&over, Measured::Over(why) if why.contains("more than 3 entries")),
            "{over:?}"
        );
        if hidden_counts {
            // With room for every entry, the directory that cannot be read
            // is met, and the tree cannot be measured.
            let over = measure(&watched(&top, 1000, 1000));
            assert!(
                matches!(&over, Measured::Over(why) if why.contains("cannot be read")),
                "{over:?}"
            );
        }
        std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn a_tree_deeper_than_the_ceiling_is_over() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join("out");
        let mut deep = top.clone();
        for _ in 0..=DEPTH_CEILING {
            deep.push("d");
        }
        std::fs::create_dir_all(&deep).unwrap();
        let over = measure(&watched(&top, u64::MAX, u64::MAX));
        assert!(
            matches!(&over, Measured::Over(why) if why.contains("deeper than")),
            "{over:?}"
        );
    }
}
