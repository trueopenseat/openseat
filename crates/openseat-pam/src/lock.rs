//! One check at a time for each account.
//!
//! A Hub that has been taken over bypasses its own throttles. Without a
//! limit here it could use all 16 places to guess one account's password.
//! With it, each account has at most one PAM call at a time: one guess
//! every few seconds, the time of a refusal.
//!
//! The lock is an exclusive, non-blocking `flock` on the file
//! `<dir>/<uid>`, taken once the account's rules have passed and before
//! PAM, and held until the answer is written. The directory belongs to
//! root (tmpfiles makes it 0700) and the program refuses it if anyone else
//! may write it, so the Hub's user cannot hold a lock. A lock that is held is a refusal at the usual time; the
//! lock ends with the process, also when it is killed.

use crate::config::owned_safely;
use rustix::fd::OwnedFd;
use rustix::fs::{FileType, FlockOperation, Mode, OFlags};
use std::path::Path;

/// Where the locks are. Made by tmpfiles (`openseat.tmpfiles`) as
/// root:root 0700; the unit binds it, writable, into an otherwise empty
/// `/run`.
pub const LOCK_DIR: &str = "/run/openseat-pam/u";

/// The directory of the locks, opened.
#[derive(Debug)]
pub struct Locks {
    dir: OwnedFd,
}

/// A lock that is held. Dropping it lets go.
#[derive(Debug)]
pub struct Held {
    _file: OwnedFd,
}

impl Locks {
    /// Opens the directory, without following a link. It must belong to
    /// `owner` (root, except in tests), and nobody else may write it.
    pub fn open(path: &Path, owner: u32) -> Result<Self, String> {
        let shown = path.display();
        let dir = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| {
            format!("cannot open the directory of locks `{shown}` (a link is not followed): {e}")
        })?;
        let stat = rustix::fs::fstat(&dir).map_err(|e| format!("cannot look at `{shown}`: {e}"))?;
        owned_safely(stat.st_uid, stat.st_mode, owner)
            .map_err(|why| format!("the directory of locks `{shown}` {why}"))?;
        Ok(Self { dir })
    }

    /// Takes the lock of `uid` if nobody holds it. `Ok(None)`: another
    /// check of the same account is going on.
    pub fn try_lock(&self, uid: u32) -> Result<Option<Held>, String> {
        let name = uid.to_string();
        let file = rustix::fs::openat(
            &self.dir,
            name.as_str(),
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NOCTTY,
            Mode::from_raw_mode(0o600),
        )
        .map_err(|e| format!("cannot open the lock of user id {uid}: {e}"))?;
        let stat = rustix::fs::fstat(&file).map_err(|e| format!("cannot look at the lock: {e}"))?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(format!("the lock of user id {uid} is not a regular file"));
        }
        match rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Some(Held { _file: file })),
            Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
            Err(e) => Err(format!("cannot lock user id {uid}: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn one_holder_per_id_until_it_lets_go() {
        let me = rustix::process::getuid().as_raw();
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let locks = Locks::open(dir.path(), me).unwrap();
        let first = locks.try_lock(1001).unwrap().expect("free");
        // Another open of the same file conflicts, in this process too.
        assert!(locks.try_lock(1001).unwrap().is_none());
        // Another id is free.
        let other = locks.try_lock(1002).unwrap().expect("free");
        drop(first);
        assert!(locks.try_lock(1001).unwrap().is_some());
        drop(other);
        let mode = std::fs::metadata(dir.path().join("1001"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn the_directory_must_be_the_owners_and_writable_by_nobody_else() {
        let me = rustix::process::getuid().as_raw();
        let dir = tempfile::tempdir().unwrap();
        let mode = |m: u32| {
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(m)).unwrap();
        };
        mode(0o700);
        assert!(Locks::open(dir.path(), me.wrapping_add(1)).is_err());
        for writable in [0o770, 0o707, 0o777] {
            mode(writable);
            assert!(Locks::open(dir.path(), me).is_err(), "{writable:o}");
        }
        mode(0o700);
        let link = dir.path().join("link");
        let target = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(target.path(), &link).unwrap();
        assert!(Locks::open(&link, me).is_err());
        assert!(Locks::open(&dir.path().join("missing"), me).is_err());
        // A lock whose name is taken by something else than a file.
        let locks = Locks::open(dir.path(), me).unwrap();
        std::fs::create_dir(dir.path().join("1003")).unwrap();
        assert!(locks.try_lock(1003).is_err());
        std::os::unix::fs::symlink("/etc/passwd", dir.path().join("1004")).unwrap();
        assert!(locks.try_lock(1004).is_err());
    }
}
