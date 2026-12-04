//! The program's own configuration, `/etc/openseat/pam.toml` (C6, C12).
//!
//! It says who may sign in; a request cannot change it. The program
//! refuses to serve unless the file and its directory belong to root and
//! nobody else may write them, every key is known, and every value is in
//! range. The floors and the refused ranges of `checks` hold whatever the
//! file says.

use openseat_types::pam_protocol::{reserved_user_name, valid_user_name};
use rustix::fs::{FileType, Mode, OFlags};
use serde::Deserialize;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Where the configuration is.
pub const DEFAULT_CONFIG: &str = "/etc/openseat/pam.toml";

/// The lowest `min_uid`: `UID_MIN` of `login.defs` on Ubuntu, Debian and
/// Rocky. Ids below are system accounts.
pub const MIN_UID_FLOOR: u32 = 1000;

/// The highest `max_uid`, 2^31 - 1.
pub const MAX_UID_CEILING: u32 = 2_147_483_647;

/// The longest configuration file read.
const MAX_FILE: u64 = 64 * 1024;

/// The most groups in `allowed_groups` or `report_groups`.
const MAX_LISTED_GROUPS: usize = 1024;

/// The configuration, checked.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// The PAM service, a file under `/etc/pam.d/`.
    pub service: String,
    /// The only user that may call. Never root.
    pub hub_user: String,
    pub min_uid: u32,
    pub max_uid: u32,
    /// Whether ids 60001 to 60513 (`systemd-homed`) may sign in.
    pub allow_homed: bool,
    /// Groups whose members may sign in. Empty: any account in range.
    pub allowed_groups: Vec<String>,
    /// The only groups reported to the Hub. Empty: every group.
    pub report_groups: Vec<String>,
    /// Whether an account whose shell is `nologin` or `false` may sign in.
    pub allow_nologin_shell: bool,
    /// Whether a member of `sudo`, `wheel`, `adm`, `admin` or `root` (or
    /// of any group with id 0) may sign in.
    pub allow_admin_accounts: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            service: "openseat".to_owned(),
            hub_user: "openseat".to_owned(),
            min_uid: MIN_UID_FLOOR,
            max_uid: 60000,
            allow_homed: false,
            allowed_groups: Vec::new(),
            report_groups: Vec::new(),
            allow_nologin_shell: false,
            allow_admin_accounts: false,
        }
    }
}

/// Whether a PAM service name names a file directly under `/etc/pam.d/`.
fn valid_service(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Whether a group name may be listed: what a directory may call a group,
/// spaces included, but no control characters.
fn valid_group(name: &str) -> bool {
    !name.is_empty() && name.len() <= 256 && !name.chars().any(char::is_control)
}

impl Config {
    /// Reads the configuration from its text and checks every value.
    pub fn parse(text: &str) -> Result<Self, String> {
        let config: Config = toml::from_str(text).map_err(|e| e.message().to_owned())?;
        config.check()?;
        Ok(config)
    }

    fn check(&self) -> Result<(), String> {
        if !valid_service(&self.service) {
            return Err(format!(
                "`service` must name a file directly under /etc/pam.d: 1 to 64 letters, digits, \
                 `.`, `_` and `-`, not beginning with `.`; it is {:?}",
                self.service
            ));
        }
        if !valid_user_name(&self.hub_user) || reserved_user_name(&self.hub_user) {
            return Err(format!(
                "`hub_user` must be a user name, and not root; it is {:?}",
                self.hub_user
            ));
        }
        if self.min_uid < MIN_UID_FLOOR {
            return Err(format!(
                "`min_uid` cannot be lower than {MIN_UID_FLOOR}; it is {}",
                self.min_uid
            ));
        }
        if self.max_uid > MAX_UID_CEILING {
            return Err(format!(
                "`max_uid` cannot be higher than {MAX_UID_CEILING}; it is {}",
                self.max_uid
            ));
        }
        if self.max_uid < self.min_uid {
            return Err(format!(
                "`max_uid` ({}) is lower than `min_uid` ({})",
                self.max_uid, self.min_uid
            ));
        }
        for (key, groups) in [
            ("allowed_groups", &self.allowed_groups),
            ("report_groups", &self.report_groups),
        ] {
            if groups.len() > MAX_LISTED_GROUPS {
                return Err(format!(
                    "`{key}` lists more than {MAX_LISTED_GROUPS} groups"
                ));
            }
            if let Some(bad) = groups.iter().find(|g| !valid_group(g)) {
                return Err(format!(
                    "`{key}` lists {bad:?}, which is not a group name of 1 to 256 bytes \
                     without control characters"
                ));
            }
        }
        Ok(())
    }

    /// Reads and checks the file. It and its directory must belong to
    /// `owner` (root, except in tests) and be writable by nobody else. The
    /// file is opened without following a link, and its owner and mode
    /// are those of the file that is read.
    pub fn read(path: &Path, owner: u32) -> Result<Self, String> {
        let shown = path.display();
        let directory = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let meta = std::fs::symlink_metadata(directory)
            .map_err(|e| format!("cannot look at the directory of `{shown}`: {e}"))?;
        if !meta.file_type().is_dir() {
            return Err(format!(
                "the directory of `{shown}` is not a directory (a link is not followed)"
            ));
        }
        owned_safely(meta.uid(), meta.mode(), owner)
            .map_err(|why| format!("the directory of `{shown}` {why}"))?;

        let fd = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NOCTTY,
            Mode::empty(),
        )
        .map_err(|e| format!("cannot open `{shown}` (a link is not followed): {e}"))?;
        let stat = rustix::fs::fstat(&fd).map_err(|e| format!("cannot look at `{shown}`: {e}"))?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(format!("`{shown}` is not a regular file"));
        }
        owned_safely(stat.st_uid, stat.st_mode, owner).map_err(|why| format!("`{shown}` {why}"))?;
        let mut text = String::new();
        std::fs::File::from(fd)
            .take(MAX_FILE + 1)
            .read_to_string(&mut text)
            .map_err(|e| format!("cannot read `{shown}`: {e}"))?;
        if text.len() as u64 > MAX_FILE {
            return Err(format!("`{shown}` is longer than {MAX_FILE} bytes"));
        }
        Self::parse(&text).map_err(|why| format!("`{shown}`: {why}"))
    }
}

/// Owned by `owner`, and writable by neither its group nor others.
pub(crate) fn owned_safely(uid: u32, mode: u32, owner: u32) -> Result<(), String> {
    if uid != owner {
        return Err(format!(
            "belongs to user id {uid}; it must belong to user id {owner}"
        ));
    }
    if mode & 0o022 != 0 {
        return Err(format!(
            "has mode {:04o}; nobody but its owner may write it",
            mode & 0o7777
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_file_gives_the_defaults() {
        let config = Config::parse("").unwrap();
        assert_eq!(config, Config::default());
        assert_eq!(config.min_uid, 1000);
        assert_eq!(config.max_uid, 60000);
        assert_eq!(config.service, "openseat");
        assert_eq!(config.hub_user, "openseat");
        assert!(!config.allow_nologin_shell && !config.allow_homed);
        assert!(!config.allow_admin_accounts);
    }

    #[test]
    fn every_key_is_read() {
        let config = Config::parse(
            r#"
            service = "openseat-test"
            hub_user = "hub"
            min_uid = 2000
            max_uid = 2147483647
            allow_homed = true
            allowed_groups = ["analysts", "domain users@corp.example"]
            report_groups = ["analysts"]
            allow_nologin_shell = true
            allow_admin_accounts = true
            "#,
        )
        .unwrap();
        assert_eq!(config.service, "openseat-test");
        assert_eq!(config.max_uid, MAX_UID_CEILING);
        assert_eq!(config.allowed_groups.len(), 2);
        assert!(config.allow_homed && config.allow_nologin_shell);
        assert!(config.allow_admin_accounts);
    }

    #[test]
    fn values_out_of_range_and_unknown_keys_are_refused() {
        for bad in [
            "min_uid = 999",
            "min_uid = 0",
            "max_uid = 2147483648",
            "min_uid = 5000\nmax_uid = 4000",
            "hub_user = \"root\"",
            "hub_user = \"Root\"",
            "hub_user = \"openseat-u61184\"",
            "hub_user = \"\"",
            "service = \"../shadow\"",
            "service = \".hidden\"",
            "service = \"\"",
            "allowed_groups = [\"\"]",
            "report_groups = [\"a\\nb\"]",
            "unknown = 1",
            "min_uid = -1",
            "service = 1",
            "allow_admin_accounts = 1",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_file_and_its_directory_must_be_the_owners_and_writable_by_nobody_else() {
        use std::os::unix::fs::PermissionsExt;
        let me = rustix::process::getuid().as_raw();
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let file = dir.path().join("pam.toml");
        std::fs::write(&file, "allowed_groups = [\"analysts\"]\n").unwrap();
        let mode = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(&file, 0o644);
        assert_eq!(
            Config::read(&file, me).unwrap().allowed_groups,
            ["analysts"]
        );
        // Another owner.
        let other = Config::read(&file, me.wrapping_add(1)).unwrap_err();
        assert!(other.contains("must belong to user id"), "{other}");
        // Writable by the group, by others.
        for writable in [0o664, 0o646] {
            mode(&file, writable);
            let why = Config::read(&file, me).unwrap_err();
            assert!(why.contains("nobody but its owner"), "{why}");
        }
        mode(&file, 0o600);
        assert!(Config::read(&file, me).is_ok());
        // A directory others may write.
        mode(dir.path(), 0o777);
        let why = Config::read(&file, me).unwrap_err();
        assert!(why.contains("directory"), "{why}");
        mode(dir.path(), 0o755);
        // A link is not followed.
        let link = dir.path().join("link.toml");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(Config::read(&link, me).is_err());
        // A directory is not a file.
        let sub = dir.path().join("sub.toml");
        std::fs::create_dir(&sub).unwrap();
        mode(&sub, 0o755);
        assert!(Config::read(&sub, me).is_err());
        // Too long.
        std::fs::write(&file, "#".repeat(70 * 1024)).unwrap();
        assert!(Config::read(&file, me).unwrap_err().contains("longer"));
        // Missing.
        assert!(Config::read(&dir.path().join("missing.toml"), me).is_err());
    }
}
