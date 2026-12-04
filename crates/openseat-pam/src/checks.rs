//! Who may sign in: the refusals before PAM, and the look-up after it
//! (C12, §2.2 and §2.3 of the design).
//!
//! Every check here holds whatever the configuration says, except where a
//! key of the configuration names it. Each refusal has a reason from a
//! fixed list, for the journal; the Hub is never told which.

use crate::config::Config;
use openseat_types::pam_protocol::{
    Account, Group, limits, reserved_user_name, valid_group_name, valid_user_name,
};
use std::path::PathBuf;

/// An account as the host's account database gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub shell: PathBuf,
}

/// The host's account database. `Nss` is the real one; tests give their
/// own, so that they need no accounts on the machine.
pub trait Directory {
    /// The account of a name (`getpwnam_r`).
    fn user(&self, name: &str) -> std::io::Result<Option<Entry>>;
    /// The account of a numeric id (`getpwuid_r`): the first name the
    /// database gives for it.
    fn user_by_uid(&self, uid: u32) -> std::io::Result<Option<Entry>>;
    /// The account's groups, its primary group among them
    /// (`getgrouplist`).
    fn group_ids(&self, name: &str, gid: u32) -> std::io::Result<Vec<u32>>;
    /// A group's name (`getgrgid_r`).
    fn group_name(&self, gid: u32) -> std::io::Result<Option<String>>;
}

/// The host's own database, through the C library's name service.
#[derive(Clone, Copy, Debug, Default)]
pub struct Nss;

fn entry(user: nix::unistd::User) -> Entry {
    Entry {
        name: user.name,
        uid: user.uid.as_raw(),
        gid: user.gid.as_raw(),
        shell: user.shell,
    }
}

impl Directory for Nss {
    fn user(&self, name: &str) -> std::io::Result<Option<Entry>> {
        let user = nix::unistd::User::from_name(name).map_err(std::io::Error::from)?;
        Ok(user.map(entry))
    }

    fn user_by_uid(&self, uid: u32) -> std::io::Result<Option<Entry>> {
        let user = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
            .map_err(std::io::Error::from)?;
        Ok(user.map(entry))
    }

    fn group_ids(&self, name: &str, gid: u32) -> std::io::Result<Vec<u32>> {
        let name = std::ffi::CString::new(name)
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        let groups = nix::unistd::getgrouplist(&name, nix::unistd::Gid::from_raw(gid))
            .map_err(std::io::Error::from)?;
        Ok(groups.into_iter().map(|g| g.as_raw()).collect())
    }

    fn group_name(&self, gid: u32) -> std::io::Result<Option<String>> {
        let group = nix::unistd::Group::from_gid(nix::unistd::Gid::from_raw(gid))
            .map_err(std::io::Error::from)?;
        Ok(group.map(|g| g.name))
    }
}

/// Why an attempt was refused, for the journal only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub reason: &'static str,
    /// The account's name, once the name is known to be one.
    pub user: Option<String>,
    /// The name of PAM's result, when PAM refused.
    pub pam: Option<String>,
    /// What went wrong, where the reason is an error of the system.
    pub detail: Option<String>,
}

impl Refusal {
    pub fn new(reason: &'static str) -> Self {
        Self {
            reason,
            user: None,
            pam: None,
            detail: None,
        }
    }

    /// A refusal of a known account.
    pub fn of(reason: &'static str, entry: &Entry) -> Self {
        Self {
            user: Some(entry.name.clone()),
            ..Self::new(reason)
        }
    }
}

/// Why a numeric id is refused, if it is. The special ranges are refused
/// whatever `max_uid` says.
pub fn uid_refusal(uid: u32, config: &Config) -> Option<&'static str> {
    match uid {
        0 => Some("the account is root"),
        // The 16- and 32-bit "no id", and `nobody`.
        65534 | 65535 | 4_294_967_295 => Some("the account's id is a \"no id\" value"),
        // systemd's dynamic users and the Hub's own unit users.
        61184..=65519 => Some("the account's id is in systemd's range of dynamic users"),
        60001..=60513 if !config.allow_homed => {
            Some("the account's id is in the range of systemd-homed")
        }
        uid if uid < config.min_uid => Some("the account's id is below min_uid"),
        uid if uid > config.max_uid => Some("the account's id is above max_uid"),
        _ => None,
    }
}

/// Whether a login shell refuses logins: one named `nologin` or `false`.
pub fn nologin_shell(shell: &std::path::Path) -> bool {
    shell
        .file_name()
        .is_some_and(|name| name == "nologin" || name == "false")
}

/// What the checks before PAM found: the account to ask PAM about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub entry: Entry,
}

/// The refusals before PAM. Nothing here depends on the password but its
/// being empty or holding a zero byte, which PAM cannot be given.
pub fn before_pam(
    user: &str,
    password: &[u8],
    config: &Config,
    directory: &dyn Directory,
) -> Result<Candidate, Refusal> {
    if password.is_empty() {
        return Err(Refusal::new("the password is empty"));
    }
    if password.contains(&0) {
        return Err(Refusal::new("the password holds a zero byte"));
    }
    if !valid_user_name(user) {
        return Err(Refusal::new("the name breaks the rule of user names"));
    }
    if reserved_user_name(user) {
        return Err(Refusal::new("the name is root or begins with openseat-"));
    }
    let entry = account(user, config, directory)?;
    Ok(Candidate { entry })
}

/// Looks a name up and applies every rule of the account: its id, its
/// shell, its groups. Run before PAM and again after it.
fn account(name: &str, config: &Config, directory: &dyn Directory) -> Result<Entry, Refusal> {
    let entry = match directory.user(name) {
        Ok(Some(entry)) => entry,
        Ok(None) => return Err(Refusal::new("no such account")),
        Err(_) => return Err(Refusal::new("the account could not be looked up")),
    };
    // The database's own name for the account. A directory may give
    // another case than the one typed; this name is the one reported.
    if !valid_user_name(&entry.name) || reserved_user_name(&entry.name) {
        return Err(Refusal::new(
            "the account's name breaks the rule of user names",
        ));
    }
    if let Some(reason) = uid_refusal(entry.uid, config) {
        return Err(Refusal::of(reason, &entry));
    }
    // One id, one name: an id that another name shares is refused, so
    // that the uid the Hub is given always means the same name. The
    // database gives the first name of an id; any other is refused here.
    match directory.user_by_uid(entry.uid) {
        Ok(Some(by_uid)) if by_uid.name == entry.name => {}
        Ok(_) => {
            return Err(Refusal::of(
                "the account's id belongs to another name too",
                &entry,
            ));
        }
        Err(_) => {
            return Err(Refusal::of(
                "the account's id could not be looked up",
                &entry,
            ));
        }
    }
    if !config.allow_nologin_shell && nologin_shell(&entry.shell) {
        return Err(Refusal::of(
            "the account's shell is nologin or false",
            &entry,
        ));
    }
    groups(&entry, config, directory)?;
    Ok(entry)
}

/// The groups whose members are refused unless `allow_admin_accounts`:
/// they may run commands as root (`sudo`, `wheel`, `admin`), read the
/// host's logs (`adm`), or are root's (`root`, and any group with id 0).
pub const ADMIN_GROUPS: [&str; 5] = ["sudo", "wheel", "adm", "admin", "root"];

/// Whether a group makes its members administrators of the host.
pub fn admin_group(gid: u32, name: Option<&str>) -> bool {
    gid == 0 || name.is_some_and(|n| ADMIN_GROUPS.contains(&n))
}

/// The groups of an account, as the answer carries them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Groups {
    pub groups: Vec<Group>,
    /// How many were left out because the answer cannot carry their
    /// names: control characters, more than 256 bytes, not UTF-8.
    pub left_out: usize,
}

/// The account's groups, checked against the administrators' groups and
/// `allowed_groups`; then only those of `report_groups`, if it lists any.
/// A group without a name, or with a name the answer cannot carry, is
/// left out.
fn groups(entry: &Entry, config: &Config, directory: &dyn Directory) -> Result<Groups, Refusal> {
    let ids = directory
        .group_ids(&entry.name, entry.gid)
        .map_err(|_| Refusal::of("the account's groups could not be read", entry))?;
    if ids.len() > limits::MAX_GROUPS {
        return Err(Refusal::of(
            "the account is in more than 1024 groups",
            entry,
        ));
    }
    let mut named = Vec::with_capacity(ids.len());
    let mut seen = Vec::with_capacity(ids.len());
    let mut left_out = 0;
    for gid in ids {
        if seen.contains(&gid) {
            continue;
        }
        seen.push(gid);
        let name = directory
            .group_name(gid)
            .map_err(|_| Refusal::of("a group's name could not be read", entry))?;
        if !config.allow_admin_accounts && admin_group(gid, name.as_deref()) {
            return Err(Refusal::of(
                "the account is in a group of administrators (sudo, wheel, adm, admin, root)",
                entry,
            ));
        }
        let Some(name) = name else { continue };
        // A name the C library could not give as UTF-8 comes with U+FFFD.
        if valid_group_name(&name) && !name.contains('\u{FFFD}') {
            named.push(Group { gid, name });
        } else {
            left_out += 1;
        }
    }
    if !config.allowed_groups.is_empty()
        && !named
            .iter()
            .any(|g| config.allowed_groups.contains(&g.name))
    {
        return Err(Refusal::of(
            "the account is in none of allowed_groups",
            entry,
        ));
    }
    if !config.report_groups.is_empty() {
        named.retain(|g| config.report_groups.contains(&g.name));
    }
    Ok(Groups {
        groups: named,
        left_out,
    })
}

/// An account PAM and every rule admitted, as it is answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Admitted {
    pub account: Account,
    /// Groups left out of the answer for their names; logged as a count.
    pub left_out_groups: usize,
}

/// After PAM said yes: the name PAM holds now is looked up again, and must
/// be the same account, still admitted by every rule. Its groups are read
/// now, for the answer.
pub fn after_pam(
    candidate: &Candidate,
    pam_user: Option<&str>,
    config: &Config,
    directory: &dyn Directory,
) -> Result<Admitted, Refusal> {
    let before = &candidate.entry;
    let Some(pam_user) = pam_user else {
        return Err(Refusal::of("PAM holds no user name", before));
    };
    if !valid_user_name(pam_user) {
        return Err(Refusal::of(
            "PAM holds a user name that breaks the rule",
            before,
        ));
    }
    let after = account(pam_user, config, directory).map_err(|mut refusal| {
        refusal.user.get_or_insert_with(|| before.name.clone());
        refusal
    })?;
    if after.uid != before.uid || after.name != before.name {
        return Err(Refusal::of(
            "PAM's user is another account than the one checked",
            before,
        ));
    }
    let groups = groups(&after, config, directory)?;
    Ok(Admitted {
        account: Account {
            uid: after.uid,
            gid: after.gid,
            name: after.name,
            groups: groups.groups,
        },
        left_out_groups: groups.left_out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_refused_ids() {
        let config = Config::default();
        for refused in [
            0, 1, 999, 60001, 60513, 60514, 61184, 65519, 65534, 65535, 200_000,
        ] {
            assert!(uid_refusal(refused, &config).is_some(), "{refused}");
        }
        for admitted in [1000, 1001, 60000] {
            assert_eq!(uid_refusal(admitted, &config), None, "{admitted}");
        }
        let wide = Config {
            max_uid: crate::config::MAX_UID_CEILING,
            ..Config::default()
        };
        for refused in [
            60001,
            60513,
            61184,
            65000,
            65519,
            65534,
            65535,
            4_294_967_295,
        ] {
            assert!(uid_refusal(refused, &wide).is_some(), "{refused}");
        }
        for admitted in [60000, 60514, 61183, 65520, 65536, 200_000, 2_147_483_647] {
            assert_eq!(uid_refusal(admitted, &wide), None, "{admitted}");
        }
        let homed = Config {
            allow_homed: true,
            ..wide
        };
        assert_eq!(uid_refusal(60001, &homed), None);
        assert_eq!(uid_refusal(60513, &homed), None);
        assert!(uid_refusal(61184, &homed).is_some());
        // allow_homed does not open what max_uid closes.
        let narrow_homed = Config {
            allow_homed: true,
            ..Config::default()
        };
        assert!(uid_refusal(60001, &narrow_homed).is_some());
    }

    #[test]
    fn nologin_shells() {
        for shell in [
            "/usr/sbin/nologin",
            "/sbin/nologin",
            "/bin/false",
            "/usr/bin/false",
        ] {
            assert!(nologin_shell(std::path::Path::new(shell)), "{shell}");
        }
        for shell in ["/bin/bash", "/bin/sh", "", "/usr/bin/nologin-not"] {
            assert!(!nologin_shell(std::path::Path::new(shell)), "{shell}");
        }
    }

    #[test]
    fn the_hosts_own_database_answers() {
        // root is in every Linux account database.
        let root = Nss.user("root").unwrap().expect("root has an account");
        assert_eq!((root.uid, root.name.as_str()), (0, "root"));
        let groups = Nss.group_ids("root", root.gid).unwrap();
        assert!(groups.contains(&root.gid));
        assert!(Nss.group_name(root.gid).unwrap().is_some());
        assert_eq!(Nss.user("openseat-no-such-account-x").unwrap(), None);
        assert_eq!(Nss.user_by_uid(0).unwrap(), Some(root));
    }

    #[test]
    fn administrators_groups() {
        for (gid, name) in [
            (27, Some("sudo")),
            (10, Some("wheel")),
            (4, Some("adm")),
            (120, Some("admin")),
            (0, Some("root")),
            (0, None),
            (0, Some("other")),
        ] {
            assert!(admin_group(gid, name), "{gid} {name:?}");
        }
        for (gid, name) in [(1000, Some("analysts")), (27, None), (5, Some("Sudo"))] {
            assert!(!admin_group(gid, name), "{gid} {name:?}");
        }
    }
}
