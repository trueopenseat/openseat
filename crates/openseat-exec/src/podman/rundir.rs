//! The Hub's directories under the runtime root with C91's entries: an
//! instance's or run's runtime directory `i/<id>`, the Hub socket's
//! directory `h/<id>`, and the socket's and the environment file's own
//! entries. The Hub makes each as their owner (umask 077, mode 0700) and
//! writes the access-control lists itself (`system.posix_acl_access` and
//! `system.posix_acl_default`, through `fsetxattr` on a descriptor it
//! holds; S8-0). Nothing here follows a link.
//!
//! | Path | Mode | Entries |
//! | --- | --- | --- |
//! | `i/<id>` | 0700 | `u:R:rwx`, `u:S:rwx`; default `u::rwx`, `u:H:rwx`, `g::-`, `o::-` |
//! | `i/<id>/env` | 0600 | `u:S:r` |
//! | `h/<id>` | 0700 | `u:R:x`, `u:S:x` |
//! | `h/<id>/s` | 0600 | `u:S:rw` |
//!
//! R is the runtime user, S the space's host id, H the Hub's user. The
//! mask of each list is the union of its named entries, so that each named
//! entry has what it says.

use rustix::fs::{AtFlags, Mode, OFlags, XattrFlags};
use std::collections::BTreeMap;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;

/// The name of the environment file in a runtime directory.
pub const ENV_FILE: &str = "env";
/// The name of the exit record in a runtime directory.
pub const EXIT_FILE: &str = "exit";
/// The directory, in the Hub's data directory, of the Hub's notes of the
/// containers it deleted with force: one file per instance, named by its
/// id, holding the path of its scope (C137(2)). It is never mounted in a
/// container, so a workload can neither remove nor forge a note.
pub const DELETED_DIR: &str = "podman-deleted";

const ACL_VERSION: u32 = 2;
const USER_OBJ: u16 = 0x01;
const USER: u16 = 0x02;
const GROUP_OBJ: u16 = 0x04;
const MASK: u16 = 0x10;
const OTHER: u16 = 0x20;
const UNDEFINED_ID: u32 = u32::MAX;

/// Read, write, execute, as an entry's bits.
pub const R: u16 = 4;
pub const W: u16 = 2;
pub const X: u16 = 1;

/// An access-control list in the kernel's form: the owner's bits, the
/// named users with theirs, nothing for the group and for others, and a
/// mask that is the union of the named users' bits.
pub fn acl(owner: u16, users: &[(u32, u16)]) -> Vec<u8> {
    let mut users = users.to_vec();
    users.sort_unstable();
    users.dedup_by_key(|(id, _)| *id);
    let mask = users.iter().fold(0, |m, (_, p)| m | p);
    let mut entries = vec![(USER_OBJ, owner, UNDEFINED_ID)];
    entries.extend(users.iter().map(|(id, p)| (USER, *p, *id)));
    entries.push((GROUP_OBJ, 0, UNDEFINED_ID));
    if !users.is_empty() {
        entries.push((MASK, mask, UNDEFINED_ID));
    }
    entries.push((OTHER, 0, UNDEFINED_ID));
    let mut out = ACL_VERSION.to_le_bytes().to_vec();
    for (tag, perm, id) in entries {
        out.extend(tag.to_le_bytes());
        out.extend(perm.to_le_bytes());
        out.extend(id.to_le_bytes());
    }
    out
}

/// The named users of a list in the kernel's form, with their bits.
pub fn named_users(bytes: &[u8]) -> Option<Vec<(u32, u16)>> {
    let body = bytes.strip_prefix(&ACL_VERSION.to_le_bytes())?;
    if body.len() % 8 != 0 {
        return None;
    }
    Some(
        body.chunks(8)
            .filter_map(|e| {
                let tag = u16::from_le_bytes([e[0], e[1]]);
                let perm = u16::from_le_bytes([e[2], e[3]]);
                let id = u32::from_le_bytes([e[4], e[5], e[6], e[7]]);
                (tag == USER).then_some((id, perm))
            })
            .collect(),
    )
}

fn set(fd: BorrowedFd<'_>, name: &str, list: &[u8]) -> io::Result<()> {
    rustix::fs::fsetxattr(fd, name, list, XattrFlags::empty()).map_err(|e| {
        io::Error::new(
            io::Error::from(e).kind(),
            format!(
                "cannot write the access-control list `{name}` ({e}); the file system must have \
                 POSIX ACLs (C91)"
            ),
        )
    })
}

fn open_dir(parent: &Path) -> io::Result<OwnedFd> {
    Ok(rustix::fs::open(
        parent,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

/// Makes `parent/<name>` mode 0700, or takes the one there when it is a
/// directory (not a link) of this process's user: a unit adopted after a
/// restart. Returns a descriptor of it.
fn make_dir(parent: &Path, name: &str) -> io::Result<OwnedFd> {
    let at = open_dir(parent)?;
    match rustix::fs::mkdirat(&at, name, Mode::from_raw_mode(0o700)) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(e) => return Err(e.into()),
    }
    let fd = rustix::fs::openat(
        &at,
        name,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let stat = rustix::fs::fstat(&fd)?;
    if stat.st_uid != rustix::process::geteuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{} is in the way: it is not a directory of the Hub's user",
                parent.join(name).display()
            ),
        ));
    }
    rustix::fs::fchmod(&fd, Mode::from_raw_mode(0o700))?;
    Ok(fd)
}

/// Makes the runtime directory `run_i/<id>` with its entries: the runtime
/// user (to mount and empty it) and the space's host id `space` may do
/// everything in it; what is made in it gives the Hub's user `hub` every
/// right by default, and nobody else any.
pub fn make_run_dir(
    run_i: &Path,
    id: &str,
    runtime: u32,
    space: u32,
    hub: u32,
) -> io::Result<OwnedFd> {
    let fd = make_dir(run_i, id)?;
    set(
        fd.as_fd(),
        "system.posix_acl_access",
        &acl(R | W | X, &[(runtime, R | W | X), (space, R | W | X)]),
    )?;
    set(
        fd.as_fd(),
        "system.posix_acl_default",
        &acl(R | W | X, &[(hub, R | W | X)]),
    )?;
    Ok(fd)
}

/// Makes the Hub socket's directory `run_h/<id>`: the runtime user (to
/// mount it) and the space's host id may pass through it.
pub fn make_socket_dir(run_h: &Path, id: &str, runtime: u32, space: u32) -> io::Result<OwnedFd> {
    let fd = make_dir(run_h, id)?;
    set(
        fd.as_fd(),
        "system.posix_acl_access",
        &acl(R | W | X, &[(runtime, X), (space, X)]),
    )?;
    Ok(fd)
}

/// Gives the socket `name` in `dir`, which the Hub bound, mode 0600 and
/// the entry `u:<space>:rw`, so that the space's workload may connect.
/// Nothing there, or anything but a socket of the Hub's user, is refused.
pub fn open_socket_to(dir: &Path, name: &str, space: u32) -> io::Result<()> {
    let at = open_dir(dir)?;
    let stat = rustix::fs::statat(&at, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::Socket
        || stat.st_uid != rustix::process::geteuid().as_raw()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} is not a socket of the Hub's user",
                dir.join(name).display()
            ),
        ));
    }
    // A socket cannot be opened for its attributes; its path is set
    // without following a link (it is a socket, checked above, in a
    // directory only the Hub's user may change).
    let path = dir.join(name);
    rustix::fs::chmodat(&at, name, Mode::from_raw_mode(0o600), AtFlags::empty())?;
    rustix::fs::lsetxattr(
        &path,
        "system.posix_acl_access",
        &acl(R | W, &[(space, R | W)]),
        XattrFlags::empty(),
    )?;
    Ok(())
}

/// Writes the environment file in the runtime directory `dir`, 0600 with
/// the entry `u:<space>:r`: the shim reads and removes it once.
pub fn write_env(
    dir: BorrowedFd<'_>,
    vars: &BTreeMap<String, String>,
    space: u32,
) -> io::Result<()> {
    openseat_shim::envfile::write(dir, ENV_FILE, vars, 0o600)?;
    let fd = rustix::fs::openat(
        dir,
        ENV_FILE,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    set(
        fd.as_fd(),
        "system.posix_acl_access",
        &acl(R | W, &[(space, R)]),
    )
}

/// Removes the environment file, when it is there.
pub fn remove_env(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(ENV_FILE));
}

/// Removes `parent/<name>` and what it holds, without following a link.
/// Succeeds when it is not there. An entry the workload made and closed to
/// the Hub fails it: the caller then has maintenance empty it.
pub fn remove(parent: &Path, name: &str) -> io::Result<()> {
    crate::hub_dir::remove(parent, name)
}

/// A note's name: an instance's id, one plain component.
fn note_name(name: &str) -> io::Result<&str> {
    if name.is_empty() || name.starts_with('.') || name.contains('/') || name.contains('\0') {
        return Err(io::Error::other("a note's name is not one plain name"));
    }
    Ok(name)
}

/// Notes in the Hub's data directory `data_dir` ([`DELETED_DIR`]) that
/// the Hub deletes the container of instance `name` with force, with the
/// path of its scope and whether the Hub read that scope before (`seen`).
/// Synced, with its directory, before the delete.
pub fn note_deleted(data_dir: &Path, name: &str, scope: &str, seen: bool) -> io::Result<()> {
    let name = note_name(name)?;
    if scope.contains('\n') {
        return Err(io::Error::other("a scope's path with a line break"));
    }
    let fd = make_dir(data_dir, DELETED_DIR)?;
    match rustix::fs::unlinkat(&fd, name, AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => {}
        Err(e) => return Err(e.into()),
    }
    let file = rustix::fs::openat(
        &fd,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?;
    let text = format!("{} {scope}\n", u8::from(seen));
    let mut file = std::fs::File::from(file);
    io::Write::write_all(&mut file, text.as_bytes())?;
    file.sync_all()?;
    rustix::fs::fsync(&fd)?;
    Ok(())
}

/// The notes directory, when there is one, checked to be the Hub's own.
fn notes_dir(data_dir: &Path) -> io::Result<Option<OwnedFd>> {
    let at = open_dir(data_dir)?;
    let fd = match rustix::fs::openat(
        &at,
        DELETED_DIR,
        OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let stat = rustix::fs::fstat(&fd)?;
    if stat.st_uid != rustix::process::geteuid().as_raw() || stat.st_mode & 0o077 != 0 {
        return Err(io::Error::other(
            "the directory of the notes of deletes is not the Hub's alone",
        ));
    }
    Ok(Some(fd))
}

/// The note of [`note_deleted`] for instance `name`: `None` when there is
/// none. A note that is not this process's user's (the Hub's), or not
/// one, is an error: not seen is not gone.
pub fn read_deleted(data_dir: &Path, name: &str) -> io::Result<Option<(String, bool)>> {
    let name = note_name(name)?;
    let hub = rustix::process::geteuid().as_raw();
    let Some(fd) = notes_dir(data_dir)? else {
        return Ok(None);
    };
    let file = match rustix::fs::openat(
        &fd,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(file) => file,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let stat = rustix::fs::fstat(&file)?;
    if stat.st_uid != hub || (stat.st_mode & 0o170_000) != 0o100_000 || stat.st_nlink != 1 {
        return Err(io::Error::other("the note of the delete is not the Hub's"));
    }
    let mut text = String::new();
    io::Read::read_to_string(
        &mut io::Read::take(std::fs::File::from(file), 4096),
        &mut text,
    )?;
    let line = text.trim_end_matches('\n');
    let (seen, path) = line
        .split_once(' ')
        .ok_or_else(|| io::Error::other("the note of the delete is not one"))?;
    let seen = match seen {
        "1" => true,
        "0" => false,
        _ => return Err(io::Error::other("the note of the delete is not one")),
    };
    if !path.starts_with('/') || path.contains('\n') {
        return Err(io::Error::other("the note of the delete is not one"));
    }
    Ok(Some((path.to_owned(), seen)))
}

/// Removes the note of instance `name`; succeeds when there is none.
pub fn forget_deleted(data_dir: &Path, name: &str) -> io::Result<()> {
    let name = note_name(name)?;
    let Some(fd) = notes_dir(data_dir)? else {
        return Ok(());
    };
    match rustix::fs::unlinkat(&fd, name, AtFlags::empty()) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// The instances that have a note.
pub fn noted_deletes(data_dir: &Path) -> io::Result<Vec<String>> {
    match notes_dir(data_dir)? {
        None => Ok(Vec::new()),
        Some(_) => crate::hub_dir::list(&data_dir.join(DELETED_DIR)),
    }
}

/// The access-control list a path has, as the kernel holds it.
pub fn read_acl(path: &Path, name: &str) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; 4096];
    let n = rustix::fs::lgetxattr(path, name, &mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_has_its_named_users_and_a_mask_of_their_bits() {
        let list = acl(R | W | X, &[(1010, R | W | X), (991, X)]);
        assert_eq!(named_users(&list), Some(vec![(991, X), (1010, R | W | X)]));
        // Version, then owner, two users, group, mask, other.
        assert_eq!(list.len(), 4 + 6 * 8);
        let mask = &list[4 + 4 * 8..4 + 5 * 8];
        assert_eq!(u16::from_le_bytes([mask[0], mask[1]]), MASK);
        assert_eq!(u16::from_le_bytes([mask[2], mask[3]]), R | W | X);
        let plain = acl(R | W, &[]);
        assert_eq!(plain.len(), 4 + 3 * 8);
    }

    /// Where the file system of the temporary directory has ACLs (it
    /// usually has), the directories carry their entries.
    #[test]
    fn the_directories_carry_their_entries_where_the_file_system_has_acls() {
        let root = tempfile::tempdir().unwrap();
        let me = rustix::process::geteuid().as_raw();
        match make_run_dir(root.path(), "a", 4242, 4343, me) {
            Ok(_) => {}
            Err(e) if e.to_string().contains("POSIX ACLs") => return,
            Err(e) => panic!("{e}"),
        }
        let users =
            named_users(&read_acl(&root.path().join("a"), "system.posix_acl_access").unwrap());
        assert_eq!(users, Some(vec![(4242, R | W | X), (4343, R | W | X)]));
        let default =
            named_users(&read_acl(&root.path().join("a"), "system.posix_acl_default").unwrap());
        assert_eq!(default, Some(vec![(me, R | W | X)]));
        let dir = open_dir(&root.path().join("a")).unwrap();
        let vars = BTreeMap::from([("A".to_owned(), "1".to_owned())]);
        write_env(dir.as_fd(), &vars, 4343).unwrap();
        let env =
            named_users(&read_acl(&root.path().join("a/env"), "system.posix_acl_access").unwrap());
        assert_eq!(env, Some(vec![(4343, R)]));
        make_socket_dir(root.path(), "h", 4242, 4343).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(root.path().join("h/s")).unwrap();
        open_socket_to(&root.path().join("h"), "s", 4343).unwrap();
        drop(listener);
        let socket =
            named_users(&read_acl(&root.path().join("h/s"), "system.posix_acl_access").unwrap());
        assert_eq!(socket, Some(vec![(4343, R | W)]));
        // Taken again for an adopted unit; a link in its place is refused.
        make_run_dir(root.path(), "a", 4242, 4343, me).unwrap();
        std::os::unix::fs::symlink(root.path(), root.path().join("l")).unwrap();
        assert!(make_run_dir(root.path(), "l", 4242, 4343, me).is_err());
        assert!(open_socket_to(&root.path().join("h"), "missing", 4343).is_err());
    }
}
