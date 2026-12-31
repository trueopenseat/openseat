//! How much a build may download and unpack, for one package and for all.

use crate::{Code, Failure};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const MIB: u64 = 1 << 20;

/// The most one package may have.
pub struct Limits {
    /// Bytes of the archive as it is downloaded.
    pub packed: u64,
    /// Bytes its files and directories take on disk.
    pub unpacked: u64,
    /// Files and directories.
    pub entries: u64,
}

/// What a file or a directory of this size takes on disk: whole blocks,
/// and one for an empty file, whose name and record cost too.
pub fn on_disk(bytes: u64) -> u64 {
    const BLOCK: u64 = 4096;
    bytes
        .max(1)
        .checked_next_multiple_of(BLOCK)
        .unwrap_or(u64::MAX)
}

impl Limits {
    /// Refuses a package with more files and directories, or more bytes on
    /// disk, than one may have.
    pub fn check(&self, entries: u64, bytes: u64, label: &str) -> Result<(), Failure> {
        let more = if entries > self.entries {
            format!("{} files and directories", self.entries)
        } else if bytes > self.unpacked {
            format!("{} MiB when it is unpacked", self.unpacked / MIB)
        } else {
            return Ok(());
        };
        Err(Failure::new(
            Code::PackageBuildFailed,
            format!("{label} has more than {more}"),
        ))
    }
}

pub const PACKAGE: Limits = Limits {
    packed: 64 * MIB,
    unpacked: 512 * MIB,
    entries: 100_000,
};

/// The most all packages of a build may have together: far more than a real
/// project, and less than the 10 GiB a build may write by default.
pub const BUILD: Limits = Limits {
    packed: 2048 * MIB,
    unpacked: 4096 * MIB,
    entries: 1_000_000,
};

/// What the packages of a build have used so far.
pub struct Budget {
    limits: Limits,
    packed: AtomicU64,
    unpacked: AtomicU64,
    entries: AtomicU64,
    stopped: AtomicBool,
}

/// What a package that is given up says. Nobody reads it: another one has
/// failed, and that one is told.
pub fn stopped() -> Failure {
    Failure::new(Code::PackageBuildFailed, "another package failed")
}

impl Budget {
    pub fn new(limits: Limits) -> Budget {
        Budget {
            limits,
            packed: AtomicU64::new(0),
            unpacked: AtomicU64::new(0),
            entries: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
        }
    }

    /// Nothing more is downloaded or written: a package has failed.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn go_on(&self) -> Result<(), Failure> {
        if self.is_stopped() {
            return Err(stopped());
        }
        Ok(())
    }

    /// Counts bytes of a download.
    pub fn download(&self, bytes: u64) -> Result<(), Failure> {
        self.go_on()?;
        add(&self.packed, bytes, self.limits.packed, || {
            format!("{} MiB of packages", self.limits.packed / MIB)
        })
    }

    /// Counts files and directories, and their size on disk, before they
    /// are written.
    pub fn write(&self, entries: u64, bytes: u64) -> Result<(), Failure> {
        self.go_on()?;
        add(&self.entries, entries, self.limits.entries, || {
            format!("{} files", self.limits.entries)
        })?;
        add(&self.unpacked, bytes, self.limits.unpacked, || {
            format!("{} MiB of unpacked files", self.limits.unpacked / MIB)
        })
    }
}

fn add(counter: &AtomicU64, n: u64, limit: u64, what: impl Fn() -> String) -> Result<(), Failure> {
    // Eight threads add at most 512 MiB at a time, so this cannot wrap.
    if counter.fetch_add(n, Ordering::Relaxed) + n > limit {
        return Err(Failure::new(
            Code::DiskLimit,
            format!(
                "the project's packages have more than {} together, the most a build may fetch. Remove dependencies",
                what()
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_packages_together_have_limits_too() {
        let budget = || {
            Budget::new(Limits {
                packed: 10,
                unpacked: 10,
                entries: 3,
            })
        };
        let full = budget();
        full.download(6).unwrap();
        full.download(4).unwrap();
        assert_eq!(full.download(1).unwrap_err().code, Code::DiskLimit);

        let full = budget();
        full.write(1, 10).unwrap();
        assert_eq!(full.write(1, 1).unwrap_err().code, Code::DiskLimit);

        let full = budget();
        for _ in 0..3 {
            full.write(1, 0).unwrap();
        }
        let failure = full.write(1, 0).unwrap_err();
        assert!(failure.message.contains("3 files"), "{failure}");

        let full = budget();
        full.stop();
        full.write(1, 1).unwrap_err();
        full.download(1).unwrap_err();
        assert_eq!([0, 1, 4096, 4097].map(on_disk), [4096, 4096, 4096, 8192]);
        assert_eq!(on_disk(u64::MAX), u64::MAX);
    }
}
