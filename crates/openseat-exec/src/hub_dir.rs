//! The directory of a unit's Hub socket, on the Hub's side.
//!
//! Each unit (an instance or a run) has a directory of its own,
//! `Layout::hub_socket_dir`, made by the Hub's user before the unit
//! starts, mode 0700. The Hub binds the unit's Hub socket in it. On the
//! systemd backend the helper then gives the directory to the space's
//! group, mode 0750, and binds it read-only into that unit alone
//! (S2B-24). It is removed, with the socket, when the unit has ended.

use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

/// Makes the directory `root/<name>`, or accepts the one there if it is a
/// real directory of this process's user (a unit adopted after a restart
/// of the Hub). `root` is made if it is missing.
pub fn make(root: &Path, name: &str) -> io::Result<PathBuf> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)?;
    let dir = root.join(name);
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => Ok(dir),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(&dir)?;
            let me = rustix::process::geteuid().as_raw();
            if meta.is_dir() && meta.uid() == me {
                Ok(dir)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "`{}` is in the way of a Hub socket directory: it is not a directory of \
                         the Hub's user",
                        dir.display()
                    ),
                ))
            }
        }
        Err(e) => Err(e),
    }
}

/// Removes the directory and what is in it. Succeeds when there is none.
/// A link in its place is removed, not followed.
pub fn remove(root: &Path, name: &str) -> io::Result<()> {
    let dir = root.join(name);
    match std::fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(meta) if meta.is_dir() => match std::fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
        Ok(_) => std::fs::remove_file(&dir),
    }
}

/// The names of the directories under `root`.
pub fn list(root: &Path) -> io::Result<Vec<String>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

/// Whether a unit may be started with its Hub socket directory `dir`:
/// either there is no directory (a unit without a Hub socket), or it holds
/// the Hub socket, which the Hub binds before it asks for the unit
/// (`Backend::hub_socket_dir`). The systemd backend's helper refuses a
/// directory without it; the `process` kind refuses it the same way, so
/// that a caller that leaves the socket out fails on every kind.
pub fn check_before_start(dir: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(meta) if !meta.is_dir() => return Ok(()),
        Ok(_) => {}
    }
    let socket = dir.join(openseat_types::paths::HUB_SOCKET_NAME);
    match std::fs::symlink_metadata(&socket) {
        Ok(meta) if std::os::unix::fs::FileTypeExt::is_socket(&meta.file_type()) => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "`{}` in the unit's Hub socket directory is not a socket",
                openseat_types::paths::HUB_SOCKET_NAME
            ),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "the unit's Hub socket directory has no socket `{}`; the Hub binds it before it \
                 asks for the unit",
                openseat_types::paths::HUB_SOCKET_NAME
            ),
        )),
        Err(e) => Err(e),
    }
}

/// The user of this process: whom a unit of the `process` and `fake`
/// backends runs as.
pub fn own_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_directory_is_made_private_kept_for_adoption_and_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("h");
        let dir = make(&root, "abcdefghijkl").unwrap();
        let meta = std::fs::metadata(&dir).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        // Asked again, as for an adopted unit: the same directory.
        std::fs::write(dir.join("kept"), b"").unwrap();
        assert_eq!(make(&root, "abcdefghijkl").unwrap(), dir);
        assert!(dir.join("kept").exists());
        assert_eq!(list(&root).unwrap(), ["abcdefghijkl"]);
        remove(&root, "abcdefghijkl").unwrap();
        assert!(!dir.exists());
        remove(&root, "abcdefghijkl").unwrap();
    }

    #[test]
    fn a_link_or_a_file_in_the_way_is_refused_and_removed_without_being_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("h");
        std::fs::create_dir(&root).unwrap();
        let target = tmp.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("keep"), b"x").unwrap();
        std::os::unix::fs::symlink(&target, root.join("link")).unwrap();
        assert!(make(&root, "link").is_err());
        remove(&root, "link").unwrap();
        assert!(target.join("keep").exists());
        std::fs::write(root.join("file"), b"").unwrap();
        assert!(make(&root, "file").is_err());
        remove(&root, "file").unwrap();
        assert!(!root.join("file").exists());
    }

    #[test]
    fn a_unit_starts_only_with_no_directory_or_one_that_holds_the_hub_socket() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("h");
        check_before_start(&root.join("none")).unwrap();
        let dir = make(&root, "abcdefghijkl").unwrap();
        let err = check_before_start(&dir).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        std::fs::write(dir.join(openseat_types::paths::HUB_SOCKET_NAME), b"").unwrap();
        assert!(check_before_start(&dir).is_err());
        std::fs::remove_file(dir.join(openseat_types::paths::HUB_SOCKET_NAME)).unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(
            dir.join(openseat_types::paths::HUB_SOCKET_NAME),
        )
        .unwrap();
        check_before_start(&dir).unwrap();
    }
}
