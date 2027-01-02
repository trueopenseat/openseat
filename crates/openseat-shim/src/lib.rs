//! The shim of the `podman` kind, `openseat-shim` (stage 4, C82).
//!
//! The binary, `shim`, is the first process of every container the Hub
//! starts: it reads and removes the environment file, gives the workload
//! the Hub's log file as its output, sets the mask to 0007 (C95), starts
//! the workload in a process group of its own, reaps every child, keeps a
//! run's deadline and writes the exit record. It also relays a build's
//! network, does the file work of maintenance containers, runs the
//! protection probes and examines an image (`selftest`). See `src/main.rs`.
//!
//! This library is what the binary, the Hub and the helper share:
//!
//! *   [`envfile`]: the environment file, written by the Hub and read and
//!     removed by the shim;
//! *   [`archive`]: the one archive format in which trees cross between
//!     the Hub's ids and the runtime's (C77, C90);
//! *   [`walk`]: the tree rules, and removing and finishing a tree;
//! *   [`volume`]: making, measuring and removing a volume (GX-27);
//! *   [`beneath`]: opening the entries of a tree somebody else wrote, one
//!     name at a time, for the helper, the proxy and the executor;
//! *   [`exit`]: the exit record, and its reading as claims (C94);
//! *   [`relay`]: the relay of a build to its proxy, moved here from
//!     `openseat-helper` behind a seam for the helper's own checks (C107);
//! *   [`exec`]: the modes `exec` and `relay` themselves, as functions of
//!     their arguments, so that the launcher of the Kubernetes agent is
//!     the same code as the shim's `exec` mode (C26);
//! *   [`signals`]: the signals blocked, passed on to the workload's
//!     group and unblocked again, and the closing of inherited
//!     descriptors;
//! *   [`sweep`]: the shim as the reaper of its descendants, and the
//!     ending of every process it leaves;
//! *   [`take_program`]: the one file a build of a Rust program hands over;
//! *   [`wire`]: the frames of the launcher–agent socket of the Kubernetes
//!     kind (stage 6, §4 "Messages"), with their JSON written by hand.
//!
//! and, for the content pods of the `kubernetes` kind (stage 6), what the
//! launcher and the agent share:
//!
//! *   [`layout`]: the two directories of a pod, the shared one and the
//!     agent's own;
//! *   [`outlog`]: the instance's log, bounded, rotated and synced (C30);
//! *   [`deadline`]: a run's deadline as time left on `CLOCK_BOOTTIME`
//!     from the last confirmation (C36), and the mark it leaves;
//! *   [`finish`]: the finishing checks of stages 1 and 2a (C30).
//!
//! Everything here reads trees, archives and files that content wrote.
//! So nothing follows a link, nothing resolves a path string twice, no
//! special file is opened, no device or set-id file is created, nothing is
//! allocated from a size or a count that content chose, and every refusal
//! names the entry. The library uses `rustix` and, for [`exec`],
//! [`signals`] and [`sweep`], `nix` with the features `signal` and
//! `process` (C82); the library holds no `unsafe`.

pub mod archive;
pub mod beneath;
pub mod cargo_credential;
pub mod deadline;
pub mod envfile;
pub mod exec;
pub mod exit;
pub mod finish;
pub mod launcher;
pub mod layout;
mod names;
pub mod outlog;
pub mod relay;
pub mod signals;
pub mod sweep;
pub mod take_program;
pub mod volume;
pub mod walk;
pub mod watch;
pub mod wire;

use std::fmt;

/// What the tree rules and the archive allow at most.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Bytes of regular files, in all.
    pub max_bytes: u64,
    /// Entries of every kind, directories included, the top not counted.
    pub max_entries: u64,
    /// Levels: an entry directly in the tree is at level 1. Never more
    /// than [`DEPTH_CEILING`], whatever is asked.
    pub max_depth: u32,
}

/// The deepest any walk or archive goes, whatever its limits say. A walk
/// holds one open directory per level.
pub const DEPTH_CEILING: u32 = 128;

impl Limits {
    /// The depth that applies: the one asked, at most [`DEPTH_CEILING`].
    pub fn depth(&self) -> u32 {
        self.max_depth.min(DEPTH_CEILING)
    }
}

/// What a tree or an archive held.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    /// Entries of every kind, the top not counted.
    pub entries: u64,
    pub directories: u64,
    pub files: u64,
    /// Symbolic links, kept as links and never followed.
    pub links: u64,
    /// Bytes of regular files.
    pub bytes: u64,
    /// The deepest level seen.
    pub depth: u32,
}

/// Why a tree or an archive was refused, and the entry that was refused:
/// its path relative to the tree, shown with every byte that is not
/// printable text escaped. Nothing outside the tree was read or changed.
/// A refused unpacking can leave part of the tree made; the caller
/// removes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// The entry, as it is shown; empty for the tree or archive as a whole.
    pub entry: String,
    pub reason: String,
    /// What refused it (C139(4)): the content, a limit, or a fault of the
    /// side that reads or writes. Told by this field, never by the words
    /// of `reason`, which hold the entry's name.
    pub kind: RefusalKind,
}

/// What a [`Refusal`] is (C139(4)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefusalKind {
    /// The tree or archive breaks a rule of its content.
    Content,
    /// It passes a limit of size or of the number of entries.
    Limit,
    /// Reading or writing failed for a reason that is not the content (an
    /// error of the kernel or the disk): a fault of the side that read or
    /// wrote, which may be tried again.
    Io,
    /// The disk or a quota was full while writing.
    NoSpace,
}

impl RefusalKind {
    /// The kind of a failed call of the system: no space, a fault of
    /// reading or writing (`EIO` and the exhaustion of a resource), or the
    /// content (any other answer, such as a permission an entry lacks).
    pub fn of_errno(e: rustix::io::Errno) -> RefusalKind {
        use rustix::io::Errno;
        match e {
            Errno::NOSPC | Errno::DQUOT => RefusalKind::NoSpace,
            Errno::IO | Errno::NOMEM | Errno::MFILE | Errno::NFILE | Errno::NOBUFS => {
                RefusalKind::Io
            }
            _ => RefusalKind::Content,
        }
    }

    /// The kind of a failure of making or changing an entry in a tree the
    /// unpacking made itself (R12): no space is no space, a name the
    /// system cannot take is the archive's, and every other error is a
    /// fault of the side that unpacks (`EACCES`, `EPERM`, `EROFS` among
    /// them), never the content's.
    pub fn of_make(e: rustix::io::Errno) -> RefusalKind {
        use rustix::io::Errno;
        match e {
            Errno::NOSPC | Errno::DQUOT => RefusalKind::NoSpace,
            Errno::NAMETOOLONG | Errno::INVAL | Errno::ILSEQ => RefusalKind::Content,
            _ => RefusalKind::Io,
        }
    }

    /// The kind of a failed read or write.
    pub fn of_io(e: &std::io::Error) -> RefusalKind {
        match e.raw_os_error() {
            Some(code) => RefusalKind::of_errno(rustix::io::Errno::from_raw_os_error(code)),
            None if e.kind() == std::io::ErrorKind::StorageFull => RefusalKind::NoSpace,
            None => RefusalKind::Io,
        }
    }

    /// The kind of a failed write of the side's own output: never the
    /// content's.
    pub fn of_write(e: &std::io::Error) -> RefusalKind {
        match RefusalKind::of_io(e) {
            RefusalKind::NoSpace => RefusalKind::NoSpace,
            _ => RefusalKind::Io,
        }
    }
}

impl Refusal {
    pub(crate) fn new(entry: impl Into<String>, reason: impl Into<String>) -> Refusal {
        Refusal {
            entry: entry.into(),
            reason: reason.into(),
            kind: RefusalKind::Content,
        }
    }

    /// The same refusal, of `kind`.
    #[must_use]
    pub fn of(mut self, kind: RefusalKind) -> Refusal {
        self.kind = kind;
        self
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.entry.is_empty() {
            f.write_str(&self.reason)
        } else {
            write!(f, "`{}` {}", self.entry, self.reason)
        }
    }
}

impl std::error::Error for Refusal {}
