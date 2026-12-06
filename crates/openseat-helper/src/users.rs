//! Accounts for the users of units.
//!
//! Found on systemd 255: a unit with `User=61300` does not start unless an
//! account with that id exists. systemd looks up the home directory and
//! the shell even for a numeric id, and fails with status 217 (`USER`)
//! when there is none. So "an id without an account" is not possible.
//!
//! The helper therefore writes a user record and a group record for each
//! id it gives to a unit, in systemd's drop-in directory `/run/userdb`.
//! `libnss-systemd` (a dependency of the package, and installed by default
//! on Ubuntu 24.04 server) makes the records visible to the name service.
//! Nothing is written to `/etc/passwd`. The records are in `/run`, so they
//! disappear at boot together with the units.
//!
//! The account is locked, has no password, no shell and `/` as its home.
//!
//! The records are readable by everyone (0644) and their directory is
//! 0755, whatever the helper's umask (its units have `UMask=0077`): a
//! process of a unit, which runs as the account's id, looks its own account
//! up, and where `systemd-userdbd` is not running `nss-systemd` reads the
//! records itself, as that process.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Where systemd reads drop-in user records that last until reboot.
pub const DEFAULT_USERDB_DIR: &str = "/run/userdb";

/// The account name of a unit user.
pub fn account_name(id: u32) -> String {
    format!("openseat-u{id}")
}

fn user_record(id: u32) -> String {
    let name = account_name(id);
    format!(
        "{{\"userName\":\"{name}\",\"uid\":{id},\"gid\":{id},\"realName\":\"True Open Seat unit \
         user\",\"homeDirectory\":\"/\",\"shell\":\"/usr/sbin/nologin\",\"disposition\":\
         \"system\",\"locked\":true}}\n"
    )
}

fn group_record(id: u32) -> String {
    let name = account_name(id);
    format!("{{\"groupName\":\"{name}\",\"gid\":{id},\"disposition\":\"system\"}}\n")
}

/// The name of the lock file in the records' directory: the serving
/// helper and `openseat-helper restore-accounts` (the early unit) both
/// hold it while they write or remove accounts (C124(9)). A name that
/// ends neither in `.user` nor in `.group` is no record.
pub const LOCK_NAME: &str = ".openseat-helper.lock";

/// How long a writer of the accounts waits for the lock on them before it
/// gives up (C128(11)): the helper then answers "busy".
pub const ACCOUNTS_LOCK_WAIT: Duration = Duration::from_secs(10);

/// Holds the lock on the accounts until dropped.
#[derive(Debug)]
pub struct AccountsLock {
    file: std::fs::File,
}

impl Drop for AccountsLock {
    /// The holder's note is cleared while the lock is still held, so that
    /// a writer that waits in vain later is never told of a holder that
    /// is gone (C136(6)): a holder that writes no note, such as the early
    /// unit of an earlier release, is then named by no one.
    fn drop(&mut self) {
        let _ = self.file.set_len(0);
    }
}

/// Why the lock on the accounts was not taken.
#[derive(Debug)]
pub enum LockError {
    /// Another writer kept it for the whole wait; what its holder noted
    /// in the lock file, if anything.
    Held(Duration, Option<String>),
    /// The lock file cannot be made, opened or locked.
    Io(std::io::Error),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LockError::Held(wait, holder) => {
                write!(
                    f,
                    "another writer of the accounts held their lock for {} seconds",
                    wait.as_secs_f64()
                )?;
                match holder {
                    Some(holder) => write!(f, " (its holder: {holder})"),
                    None => Ok(()),
                }
            }
            LockError::Io(e) => e.fmt(f),
        }
    }
}

/// The most of a holder's note that is read back.
const MAX_HOLDER_NOTE: u64 = 200;

/// Takes the lock on the accounts in `dir`, waiting at most `wait` for
/// another holder. Makes the directory when it is missing. `holder` says
/// who takes it and for what; it is written into the lock file, so that
/// a writer that waits in vain can say what held it. Only root can write
/// there.
///
/// The lock is `flock`'s, which belongs to the open file: a thread that
/// takes it while another open of the file in this same process holds it
/// waits for that one too, so no holder takes it a second time. It is
/// held only while accounts are read or written (C130(4)).
pub fn lock_accounts(dir: &Path, wait: Duration, holder: &str) -> Result<AccountsLock, LockError> {
    make_dir(dir).map_err(LockError::Io)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(dir.join(LOCK_NAME))
        .map_err(LockError::Io)?;
    let deadline = Instant::now() + wait;
    loop {
        match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {
                // A note that cannot be written is no reason to fail.
                let _ = file.set_len(0);
                let _ = std::os::unix::fs::FileExt::write_all_at(&file, holder.as_bytes(), 0);
                return Ok(AccountsLock { file });
            }
            Err(rustix::io::Errno::WOULDBLOCK | rustix::io::Errno::INTR) => {
                if Instant::now() >= deadline {
                    return Err(LockError::Held(wait, holder_note(&file)));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(LockError::Io(e.into())),
        }
    }
}

/// What the holder of the lock wrote into the lock file: printable
/// characters only, at most [`MAX_HOLDER_NOTE`] bytes.
fn holder_note(file: &std::fs::File) -> Option<String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    let mut file = file;
    std::io::Seek::rewind(&mut file).ok()?;
    file.take(MAX_HOLDER_NOTE).read_to_end(&mut bytes).ok()?;
    let note: String = String::from_utf8_lossy(&bytes)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    (!note.trim().is_empty()).then(|| note.trim().to_owned())
}

/// A temporary name in the records' directory that no other process, and
/// no other call of this one, uses: the process id and a counter.
fn temporary_name(dir: &Path, name: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".{name}.{}-{n}.new", std::process::id()))
}

/// Makes the records' directory when it is missing: 0755, whatever the
/// umask, since everyone reads the records.
fn make_dir(dir: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(dir).is_err() {
        std::fs::create_dir_all(dir)?;
        // Made here: under the helper's umask it would be 0700.
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// The mode of a record: everyone looks accounts up.
const RECORD_MODE: u32 = 0o644;

/// Writes `content` to `dir/name` through a temporary file, so that a
/// reader never sees half a record. The mode is set on the file itself,
/// so the umask does not narrow it; a record of the right content but
/// another mode (written by an earlier release) is written again.
fn write_file(dir: &Path, name: &str, content: &str) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let target = dir.join(name);
    if std::fs::read_to_string(&target).is_ok_and(|have| have == content)
        && std::fs::symlink_metadata(&target)
            .is_ok_and(|m| m.file_type().is_file() && m.mode() & 0o7777 == RECORD_MODE)
    {
        return Ok(());
    }
    let temporary = temporary_name(dir, name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(RECORD_MODE)
        .open(&temporary)?;
    file.set_permissions(std::fs::Permissions::from_mode(RECORD_MODE))?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&temporary, &target).inspect_err(|_| {
        let _ = std::fs::remove_file(&temporary);
    })
}

fn link(dir: &Path, name: &str, to: &str) -> std::io::Result<()> {
    let target = dir.join(name);
    if std::fs::read_link(&target).is_ok_and(|have| have == Path::new(to)) {
        return Ok(());
    }
    let temporary = temporary_name(dir, name);
    std::os::unix::fs::symlink(to, &temporary)?;
    std::fs::rename(&temporary, &target).inspect_err(|_| {
        let _ = std::fs::remove_file(&temporary);
    })
}

/// The four names of one account: the records by name and the links by id.
fn names(id: u32) -> [String; 4] {
    let name = account_name(id);
    [
        format!("{name}.user"),
        format!("{name}.group"),
        format!("{id}.user"),
        format!("{id}.group"),
    ]
}

/// Makes sure the account of a unit user exists. The directory is root's
/// and only root can write to it; it is created when missing.
pub fn ensure_account(dir: &Path, id: u32) -> Result<(), String> {
    if id == 0 {
        return Err("no account is written for id 0".to_owned());
    }
    let [user, group, user_link, group_link] = names(id);
    let all = || -> std::io::Result<()> {
        make_dir(dir)?;
        let meta = std::fs::symlink_metadata(dir)?;
        use std::os::unix::fs::MetadataExt;
        if !meta.file_type().is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err(std::io::Error::other(
                "it is not a directory of root that only root can write to",
            ));
        }
        write_file(dir, &user, &user_record(id))?;
        write_file(dir, &group, &group_record(id))?;
        link(dir, &user_link, &user)?;
        link(dir, &group_link, &group)
    };
    all().map_err(|e| {
        format!(
            "cannot write the account of unit user {id} to `{}`: {e}",
            dir.display()
        )
    })
}

/// Removes the account of a unit user. Missing files are not an error.
pub fn remove_account(dir: &Path, id: u32) {
    for name in names(id) {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

/// The directory the records go to.
pub fn default_dir() -> PathBuf {
    PathBuf::from(DEFAULT_USERDB_DIR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_account_is_two_records_and_two_links_by_id() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("userdb");
        ensure_account(&db, 61300).unwrap();
        let user: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(db.join("openseat-u61300.user")).unwrap(),
        )
        .unwrap();
        assert_eq!(user["userName"], "openseat-u61300");
        assert_eq!(user["uid"], 61300);
        assert_eq!(user["gid"], 61300);
        assert_eq!(user["locked"], true);
        assert_eq!(user["shell"], "/usr/sbin/nologin");
        let group: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(db.join("openseat-u61300.group")).unwrap(),
        )
        .unwrap();
        assert_eq!(group["groupName"], "openseat-u61300");
        assert_eq!(group["gid"], 61300);
        assert_eq!(
            std::fs::read_link(db.join("61300.user")).unwrap(),
            Path::new("openseat-u61300.user")
        );
        assert_eq!(
            std::fs::read_link(db.join("61300.group")).unwrap(),
            Path::new("openseat-u61300.group")
        );
        // Asking again changes nothing and leaves no temporary file.
        ensure_account(&db, 61300).unwrap();
        assert_eq!(std::fs::read_dir(&db).unwrap().count(), 4);
        remove_account(&db, 61300);
        assert_eq!(std::fs::read_dir(&db).unwrap().count(), 0);
        remove_account(&db, 61300);
    }

    /// A temporary name of another writer (another process, or an earlier
    /// release) is not taken or removed (C124(9)).
    #[test]
    fn the_temporary_names_are_this_call_s_own() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["openseat-u61303.user", "61303.user"] {
            std::fs::write(dir.path().join(format!(".{name}.new")), "theirs").unwrap();
        }
        ensure_account(dir.path(), 61303).unwrap();
        for name in ["openseat-u61303.user", "61303.user"] {
            assert_eq!(
                std::fs::read_to_string(dir.path().join(format!(".{name}.new"))).unwrap(),
                "theirs"
            );
        }
        // Besides those two, only the four names of the account.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 6);
    }

    /// The lock is one for every process: a second holder waits.
    #[test]
    fn the_lock_on_the_accounts_waits_for_its_holder() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("userdb");
        let held = lock_accounts(&db, ACCOUNTS_LOCK_WAIT, "a test (the holder)").unwrap();
        let (sent, waited) = std::sync::mpsc::channel();
        let other = db.clone();
        let thread = std::thread::spawn(move || {
            let _lock = lock_accounts(&other, ACCOUNTS_LOCK_WAIT, "a test").unwrap();
            sent.send(()).unwrap();
        });
        assert!(
            waited
                .recv_timeout(std::time::Duration::from_millis(300))
                .is_err(),
            "the lock was taken twice"
        );
        drop(held);
        waited
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the lock is free once dropped");
        thread.join().unwrap();
    }

    /// The wait for the lock has a limit (C128(11)).
    #[test]
    fn the_wait_for_the_lock_on_the_accounts_ends() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("userdb");
        let held = lock_accounts(&db, ACCOUNTS_LOCK_WAIT, "a test (the holder)").unwrap();
        let started = Instant::now();
        let (sent, answered) = std::sync::mpsc::channel();
        let other = db.clone();
        std::thread::spawn(move || {
            let _ = sent.send(lock_accounts(&other, Duration::from_millis(300), "a test").err());
        });
        // Without a limit it would wait for as long as the lock is held.
        let Ok(error) = answered.recv_timeout(Duration::from_secs(5)) else {
            drop(held);
            panic!("the wait for the lock did not end");
        };
        let took = started.elapsed();
        let error = error.expect("the lock was taken twice");
        assert!(matches!(error, LockError::Held(..)), "{error}");
        // It says what held the lock, as its holder noted it, and blames
        // no one else (C130(4)).
        assert!(
            error
                .to_string()
                .contains("its holder: a test (the holder)"),
            "{error}"
        );
        assert!(took >= Duration::from_millis(300), "{took:?}");
        assert!(took < Duration::from_secs(5), "{took:?}");
        drop(held);
        lock_accounts(&db, Duration::from_millis(300), "a test").unwrap();
    }

    /// A holder's note goes with its lock (C136(6)): a writer that later
    /// waits in vain for a holder that writes no note, such as the early
    /// unit of an earlier release, is not told of the holder before it.
    #[test]
    fn the_note_of_a_holder_that_let_go_names_no_one() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("userdb");
        drop(lock_accounts(&db, ACCOUNTS_LOCK_WAIT, "a test (gone since)").unwrap());
        // Another writer takes the lock and writes no note.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(db.join(LOCK_NAME))
            .unwrap();
        rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive).unwrap();
        let error =
            lock_accounts(&db, Duration::from_millis(100), "a test").expect_err("the lock is held");
        assert!(matches!(error, LockError::Held(_, None)), "{error}");
        assert!(!error.to_string().contains("gone since"), "{error}");
    }

    #[test]
    fn a_planted_link_is_replaced_and_root_gets_no_account() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::write(&outside, "untouched").unwrap();
        std::os::unix::fs::symlink(&outside, dir.path().join("openseat-u61301.user")).unwrap();
        ensure_account(dir.path(), 61301).unwrap();
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "untouched");
        assert!(
            std::fs::symlink_metadata(dir.path().join("openseat-u61301.user"))
                .unwrap()
                .file_type()
                .is_file()
        );
        assert!(ensure_account(dir.path(), 0).is_err());
    }

    #[test]
    fn a_directory_others_can_write_to_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let err = ensure_account(dir.path(), 61302).unwrap_err();
        assert!(err.contains("only root can write"), "{err}");
    }
}
