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
    let temporary = dir.join(format!(".{name}.new"));
    let _ = std::fs::remove_file(&temporary);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(RECORD_MODE)
        .open(&temporary)?;
    file.set_permissions(std::fs::Permissions::from_mode(RECORD_MODE))?;
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&temporary, &target)
}

fn link(dir: &Path, name: &str, to: &str) -> std::io::Result<()> {
    let target = dir.join(name);
    if std::fs::read_link(&target).is_ok_and(|have| have == Path::new(to)) {
        return Ok(());
    }
    let temporary = dir.join(format!(".{name}.new"));
    let _ = std::fs::remove_file(&temporary);
    std::os::unix::fs::symlink(to, &temporary)?;
    std::fs::rename(&temporary, &target)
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
        if std::fs::symlink_metadata(dir).is_err() {
            std::fs::create_dir_all(dir)?;
            // Made here: under the helper's umask it would be 0700.
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
        }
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
