//! Small things the modules share.

use openseat_types::error::{Error, ErrorCode};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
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

/// A fault of the Hub itself that stopped a deployment or a change.
pub(crate) fn internal(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::DeployInterrupted, message)
}

/// Removes a tree that may hold read-only directories. Links are removed,
/// never followed. Succeeds when nothing is there.
pub(crate) fn remove_tree(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !meta.is_dir() {
        return fs::remove_file(path);
    }
    // A directory must be writable for its entries to be removed.
    let mode = meta.permissions().mode();
    fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700))?;
    for entry in fs::read_dir(path)? {
        remove_tree(&entry?.path())?;
    }
    fs::remove_dir(path)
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
