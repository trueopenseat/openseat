//! What the helper reads about its host: the local accounts and the
//! host's own addresses.
//!
//! Accounts are read from `/etc/passwd` and `/etc/group`, not through the
//! name service: a root program that loads name-service modules runs more
//! code than this one should. An account that exists only in a network
//! directory is therefore not seen by the check of `isolation.uid_range`;
//! the packaging notes say so.

use crate::unit::Net;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;

/// The local accounts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Accounts {
    /// Name, user id, primary group id.
    pub users: Vec<(String, u32, u32)>,
    /// Name, group id.
    pub groups: Vec<(String, u32)>,
}

impl Accounts {
    /// Reads the text of `/etc/passwd` and of `/etc/group`. Lines that are
    /// not entries are skipped.
    pub fn parse(passwd: &str, group: &str) -> Self {
        let users = passwd
            .lines()
            .filter_map(|line| {
                let mut parts = line.split(':');
                let name = parts.next()?;
                let uid = parts.nth(1)?.parse().ok()?;
                let gid = parts.next()?.parse().ok()?;
                Some((name.to_owned(), uid, gid))
            })
            .collect();
        let groups = group
            .lines()
            .filter_map(|line| {
                let mut parts = line.split(':');
                let name = parts.next()?;
                let gid = parts.nth(1)?.parse().ok()?;
                Some((name.to_owned(), gid))
            })
            .collect();
        Self { users, groups }
    }

    /// Reads the host's files.
    pub fn read() -> std::io::Result<Self> {
        Ok(Self::parse(
            &std::fs::read_to_string("/etc/passwd")?,
            &std::fs::read_to_string("/etc/group")?,
        ))
    }

    /// The user and group id of an account.
    pub fn user(&self, name: &str) -> Option<(u32, u32)> {
        self.users
            .iter()
            .find(|(n, _, _)| n == name)
            .map(|(_, uid, gid)| (*uid, *gid))
    }
}

/// The IPv4 addresses of the host, from the text of `/proc/net/fib_trie`:
/// every address with a `/32 host LOCAL` entry.
pub fn parse_fib_trie(text: &str) -> Vec<Ipv4Addr> {
    let mut found = Vec::new();
    let mut last: Option<Ipv4Addr> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("|-- ") {
            last = rest.trim().parse().ok();
        } else if line.starts_with("/32 host LOCAL")
            && let Some(address) = last
            && !found.contains(&address)
        {
            found.push(address);
        }
    }
    found
}

/// The IPv6 addresses of the host, from the text of `/proc/net/if_inet6`:
/// the first field of each line, 32 hexadecimal characters.
pub fn parse_if_inet6(text: &str) -> Vec<Ipv6Addr> {
    let mut found = Vec::new();
    for line in text.lines() {
        let Some(hex) = line.split_whitespace().next() else {
            continue;
        };
        if hex.len() != 32 {
            continue;
        }
        if let Ok(bits) = u128::from_str_radix(hex, 16) {
            let address = Ipv6Addr::from(bits);
            if !found.contains(&address) {
                found.push(address);
            }
        }
    }
    found
}

/// The host's own addresses, each as a block of one address. They are read
/// once, when the helper starts: an address the host gains later is not
/// denied to instances until the helper is restarted.
pub fn addresses() -> std::io::Result<Vec<Net>> {
    let mut nets: Vec<Net> = parse_fib_trie(&std::fs::read_to_string("/proc/net/fib_trie")?)
        .into_iter()
        .map(|a| Net::host(IpAddr::V4(a)))
        .collect();
    // A host without IPv6 has no such file.
    match std::fs::read_to_string("/proc/net/if_inet6") {
        Ok(text) => nets.extend(
            parse_if_inet6(&text)
                .into_iter()
                .map(|a| Net::host(IpAddr::V6(a))),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    Ok(nets)
}

/// The controllers that units can be given by the service manager whose
/// control-group tree is mounted at `cgroup_dir`: those at the top of the
/// tree. Not those of `system.slice`: systemd turns `cpu` on in a slice only
/// while a unit there has a limit for it, so that list lacks it on a host
/// that has it and has not started such a unit yet. Empty where the tree is
/// not the unified one.
pub fn controllers(cgroup_dir: &Path) -> String {
    std::fs::read_to_string(cgroup_dir.join("cgroup.controllers")).unwrap_or_default()
}

/// The control-group controllers a unit's limits need that are not in
/// the text of a `cgroup.controllers` file.
pub fn missing_controllers(enabled: &str) -> Vec<&'static str> {
    ["memory", "pids", "cpu"]
        .into_iter()
        .filter(|needed| !enabled.split_whitespace().any(|have| have == *needed))
        .collect()
}

/// The databases of `/etc/nsswitch.conf`, of `passwd` and `group`, that
/// do not list `systemd`. A unit runs as a numeric user whose account the
/// helper writes for systemd's user database (see `users`); systemd looks
/// the account up through the name service, so without the `systemd`
/// module no unit starts (status 217). The module is the package
/// `libnss-systemd` on Debian and Ubuntu and part of `systemd` on RHEL;
/// who lists it in the file differs between distributions.
pub fn nsswitch_without_systemd(nsswitch_conf: &str) -> Vec<&'static str> {
    ["passwd", "group"]
        .into_iter()
        .filter(|database| {
            !nsswitch_conf.lines().any(|line| {
                let line = line.split('#').next().unwrap_or("");
                line.split_once(':').is_some_and(|(name, sources)| {
                    name.trim() == *database
                        && sources.split_whitespace().any(|source| source == "systemd")
                })
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_account_databases_must_list_the_systemd_module() {
        // Ubuntu 24.04 and Debian 13 with libnss-systemd, and RHEL 9.
        let debian =
            "passwd:         files systemd\ngroup:          files systemd\nshadow: files\n";
        let rhel = "passwd:     sss files systemd\ngroup:      sss files systemd\n";
        assert!(nsswitch_without_systemd(debian).is_empty());
        assert!(nsswitch_without_systemd(rhel).is_empty());
        // A bare image, a line that was commented out, a module of a
        // similar name, and another database that has it.
        assert_eq!(
            nsswitch_without_systemd("passwd: files\ngroup: files\n"),
            ["passwd", "group"]
        );
        assert_eq!(
            nsswitch_without_systemd("passwd: files # systemd\ngroup: files systemd\n"),
            ["passwd"]
        );
        assert_eq!(
            nsswitch_without_systemd(
                "#passwd: files systemd\npasswd: files mysystemd\nshadow: systemd\n"
            ),
            ["passwd", "group"]
        );
        assert_eq!(nsswitch_without_systemd(""), ["passwd", "group"]);
    }

    #[test]
    fn limits_need_the_memory_pids_and_cpu_controllers() {
        assert!(missing_controllers("cpuset cpu io memory hugetlb pids rdma misc\n").is_empty());
        assert_eq!(missing_controllers("hugetlb\n"), ["memory", "pids", "cpu"]);
        assert_eq!(missing_controllers("cpuset memory"), ["pids", "cpu"]);
        // An unreadable file is no controller at all.
        assert_eq!(missing_controllers(""), ["memory", "pids", "cpu"]);
    }

    #[test]
    fn a_controller_that_no_slice_uses_yet_is_not_missing() {
        let dir = tempfile::tempdir().unwrap();
        // systemd 252 and 257 right after the boot, on a host with all three.
        let slice = dir.path().join("system.slice");
        std::fs::create_dir(&slice).unwrap();
        std::fs::write(slice.join("cgroup.controllers"), "memory pids\n").unwrap();
        let top = dir.path().join("cgroup.controllers");
        std::fs::write(&top, "cpuset cpu io memory pids\n").unwrap();
        assert!(missing_controllers(&controllers(dir.path())).is_empty());
        // The top lacks it: no unit can be given it.
        std::fs::write(&top, "memory pids\n").unwrap();
        assert_eq!(missing_controllers(&controllers(dir.path())), ["cpu"]);
        // Control groups of version 1 have no such file.
        std::fs::remove_file(&top).unwrap();
        assert_eq!(
            missing_controllers(&controllers(dir.path())),
            ["memory", "pids", "cpu"]
        );
    }

    #[test]
    fn accounts_are_read_and_broken_lines_are_skipped() {
        let accounts = Accounts::parse(
            "root:x:0:0:root:/root:/bin/bash\n\
             openseat:x:997:995::/var/lib/openseat:/usr/sbin/nologin\n\
             # a comment\n\
             broken:x:notanumber:1::/:/bin/sh\n\
             \n",
            "root:x:0:\nopenseat:x:995:\nstaff:x:50:alice,bob\nbad\n",
        );
        assert_eq!(accounts.user("openseat"), Some((997, 995)));
        assert_eq!(accounts.user("root"), Some((0, 0)));
        assert_eq!(accounts.user("broken"), None);
        assert_eq!(accounts.user("nobody"), None);
        assert_eq!(accounts.users.len(), 2);
        assert_eq!(
            accounts.groups,
            [
                ("root".to_owned(), 0),
                ("openseat".to_owned(), 995),
                ("staff".to_owned(), 50)
            ]
        );
    }

    #[test]
    fn the_hosts_ipv4_addresses_are_the_local_host_entries() {
        let text = "\
Main:
  +-- 0.0.0.0/0 3 0 5
     |-- 0.0.0.0
        /0 universe UNICAST
     +-- 10.0.0.0/24 2 0 2
        |-- 10.0.0.0
           /24 link UNICAST
        |-- 10.0.0.5
           /32 host LOCAL
        |-- 10.0.0.255
           /32 link BROADCAST
     +-- 127.0.0.0/8 2 0 2
        |-- 127.0.0.1
           /32 host LOCAL
Local:
        |-- 10.0.0.5
           /32 host LOCAL
";
        assert_eq!(
            parse_fib_trie(text),
            ["10.0.0.5".parse::<Ipv4Addr>().unwrap(), Ipv4Addr::LOCALHOST]
        );
        assert!(parse_fib_trie("").is_empty());
    }

    #[test]
    fn the_hosts_ipv6_addresses_are_read() {
        let text = "\
00000000000000000000000000000001 01 80 10 80       lo
fe800000000000000042acfffe110002 02 40 20 80     eth0
garbage
";
        assert_eq!(
            parse_if_inet6(text),
            [
                Ipv6Addr::LOCALHOST,
                "fe80::42:acff:fe11:2".parse::<Ipv6Addr>().unwrap()
            ]
        );
    }
}
