//! How much a build may download and unpack, for one package and for all.

use crate::{Code, Failure};
use std::sync::atomic::{AtomicU64, Ordering};

const MIB: u64 = 1 << 20;

/// The most one package may have.
pub struct Limits {
    /// Bytes of the archive as it is downloaded.
    pub packed: u64,
    /// Bytes of its files.
    pub unpacked: u64,
    /// Files and directories.
    pub entries: u64,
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
}

impl Budget {
    pub fn new(limits: Limits) -> Budget {
        Budget {
            limits,
            packed: AtomicU64::new(0),
            unpacked: AtomicU64::new(0),
            entries: AtomicU64::new(0),
        }
    }

    /// Counts bytes of a download.
    pub fn download(&self, bytes: u64) -> Result<(), Failure> {
        add(&self.packed, bytes, self.limits.packed, || {
            format!("{} MiB of packages", self.limits.packed / MIB)
        })
    }

    /// Counts a file or a directory before it is written.
    pub fn write(&self, bytes: u64) -> Result<(), Failure> {
        add(&self.entries, 1, self.limits.entries, || {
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
        full.write(10).unwrap();
        assert_eq!(full.write(1).unwrap_err().code, Code::DiskLimit);

        let full = budget();
        for _ in 0..3 {
            full.write(0).unwrap();
        }
        let failure = full.write(0).unwrap_err();
        assert!(failure.message.contains("3 files"), "{failure}");
    }
}
