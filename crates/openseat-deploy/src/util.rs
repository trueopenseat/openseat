//! Small things the modules share.

use openseat_types::error::{Error, ErrorCode};
use std::fs;
use std::io;
use std::path::Path;

/// An error of the Hub's own host, such as a file that cannot be written.
/// A full disk is `storage.no_space`; anything else has no code of its own
/// and is reported as `deploy.interrupted`, whose fault is the Hub's.
pub(crate) fn io_error(what: &str, err: &io::Error) -> Error {
    if err.kind() == io::ErrorKind::StorageFull {
        Error::new(
            ErrorCode::StorageNoSpace,
            format!("{what}: the disk is full. Free space in the data directory and try again"),
        )
    } else {
        internal(format!("{what}: {err}"))
    }
}

/// How long a caller waits before it reads again what a write whose
/// answer was lost (`Unavailable`) may have committed (C41).
pub(crate) const AFTER_UNAVAILABLE: std::time::Duration = std::time::Duration::from_secs(5);

/// How many times a caller reads again after `Unavailable` before it
/// gives the error back: a minute, for callers that are not a run's end.
pub(crate) const REREADS: usize = 12;

/// A fault of the Hub itself that stopped a deployment or a change.
pub(crate) fn internal(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::DeployInterrupted, message)
}

/// Removes a tree that may hold read-only directories. Links are removed,
/// never followed, also when a directory is swapped for a link while this
/// runs: below `path` every step is made from an open directory. Succeeds
/// when nothing is there.
pub(crate) fn remove_tree(path: &Path) -> io::Result<()> {
    openseat_exec::runs::remove_tree(path)
}

/// The bytes of the files under a tree. Links are not followed.
pub(crate) fn tree_size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return if meta.is_file() { meta.len() } else { 0 };
    }
    fs::read_dir(path).map_or(0, |entries| {
        entries
            .flatten()
            .map(|entry| tree_size(&entry.path()))
            .sum()
    })
}
