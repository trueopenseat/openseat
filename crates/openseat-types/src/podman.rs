//! The constants of the `podman` kind (stage 4, piece 4.3-E): where its
//! socket, its trees and its files are, who owns them, and the defaults of
//! its configuration.
//!
//! Nothing here changes a path of the package or of the `systemd` kind
//! (C88): [`crate::paths::Layout`] is unchanged. Everything below is made by
//! the set-up script that `openseat-hub containers setup --print` prints,
//! which root runs once (C70, C89).

use std::net::IpAddr;
use std::path::{Path, PathBuf};

/// The runtime's API socket, served by the runtime user's `podman.socket`.
pub const DEFAULT_SOCKET: &str = "/run/openseat-podman/podman.sock";
/// The directory of the default socket: `openseat-runtime:openseat 0750`,
/// made by the set-up's `tmpfiles.d` file at every boot (C70, A8, A9).
pub const SOCKET_DIR: &str = "/run/openseat-podman";
/// The user that runs Podman and every container (C70).
pub const DEFAULT_RUNTIME_USER: &str = "openseat-runtime";
/// The runtime user's primary group, made by the set-up (C88). The group
/// of the kind's directories that the runtime passes through.
pub const RUNTIME_GROUP: &str = "openseat-runtime";
/// The runtime user's home: Podman's storage, 0700.
pub const RUNTIME_HOME: &str = "/var/lib/openseat-runtime";
/// The Hub's user and group, as the package makes them.
pub const HUB_USER: &str = "openseat";
pub const HUB_GROUP: &str = "openseat";
/// The set-up's record: its version alone, one line (C83).
pub const SETUP_FILE: &str = "/etc/openseat/podman-setup";
/// The version of the set-up. A Hub establishes its protections again
/// when the recorded version differs (C83). Still 1 although what it
/// writes has changed since: no set-up has been released. Bump it, with
/// [`CONF_CANARY_VALUE`], at the first change after a release.
pub const SETUP_VERSION: u32 = 1;
/// The one `containers.conf` Podman reads (C113): root's, mode 0644,
/// written by the set-up. The runtime user's `podman.service` sets
/// `CONTAINERS_CONF` to it, so that Podman reads no other system or user
/// configuration file. 4.3-F compares it with what `info` reports, where
/// `info` reports it.
pub const CONTAINERS_CONF: &str = "/etc/openseat/podman-containers.conf";
/// The empty mounts file the API service is started with
/// (`--default-mounts-file`), so that no `mounts.conf` of the host or of
/// the runtime user adds a mount to a container (C115(4)). Root's, 0644,
/// written by the set-up. `containers.conf` cannot name it: containers
/// 0.57 does not read `default_mounts_file` from the file.
pub const MOUNTS_FILE: &str = "/etc/openseat/podman-mounts.conf";
/// The annotation [`CONTAINERS_CONF`] gives every container (C115(4)).
/// 4.3-F reads it back from a probe container's `inspect`: present with
/// [`CONF_CANARY_VALUE`], the API read that file.
pub const CONF_CANARY_KEY: &str = "io.openseat.containers-conf";
/// The canary's value: [`SETUP_VERSION`], as text.
pub const CONF_CANARY_VALUE: &str = "1";

/// The address the DNS of a container with an allowed network comes
/// from, through pasta (C92). Allowed by the address rules.
pub const DNS_ADDRESS: &str = "169.254.1.1/32";
/// What the address rules deny besides the host's own addresses (C92,
/// C115(5)): both link-local ranges, which hold the IPv4 metadata address
/// of every provider that uses 169.254.169.254, and the known metadata and
/// platform endpoints outside them. A list of known endpoints, as of
/// 2026-12-05, each from the provider's own documentation; not a promise
/// that no provider has another.
///
/// * `fd00:ec2::254`: AWS, the instance metadata service over IPv6
///   (EC2 user guide, "Access instance metadata").
/// * `fd00:ec2::23`: AWS, the EKS Pod Identity Agent, which hands out
///   credentials; its IPv4 address 169.254.170.23 is link-local (EKS
///   user guide, "Set up the Amazon EKS Pod Identity Agent").
/// * `fd00:a9fe:a9fe::1`: Akamai (Linode), the Metadata service, with a
///   token endpoint and user data; its other IPv6 address
///   `fe80::a9fe:a9fe` is link-local (Akamai TechDocs, "Use the Metadata
///   service API").
/// * `fd20:ce::254`: Google Cloud, the metadata server on IPv6-only
///   instances (Compute Engine, "Query VM metadata").
/// * `fd00:c1::a9fe:a9fe`: Oracle Cloud, the instance metadata service on
///   IPv6-only VNICs (OCI, "Getting Instance Metadata").
/// * `100.100.100.200`: Alibaba Cloud, the instance metadata service.
/// * `168.63.129.16`: Azure, the WireServer (the VM agent's channel, with
///   the goal state and extension settings) and Azure's DNS (Azure
///   Virtual Network, "What is IP address 168.63.129.16?").
///
/// Left out: Scaleway's `fd00:42::42`, which only a third party's
/// documentation (cloud-init's) names; Scaleway's own pages could not be
/// read for it (C118(4): a provider's own documentation).
pub const DENIED_RANGES: [&str; 9] = [
    "169.254.0.0/16",
    "fe80::/10",
    "fd00:ec2::254/128",
    "fd00:ec2::23/128",
    "fd00:a9fe:a9fe::1/128",
    "fd20:ce::254/128",
    "fd00:c1::a9fe:a9fe/128",
    "100.100.100.200/32",
    "168.63.129.16/32",
];
/// The metadata addresses establishment's probe must find unreachable
/// (4.3-F): each is inside [`DENIED_RANGES`]. 169.254.169.254 stands for
/// every provider that uses it (AWS, Azure, Google Cloud, Oracle Cloud and
/// others).
pub const METADATA_ADDRESSES: [&str; 8] = [
    "169.254.169.254",
    "fd00:ec2::254",
    "fd00:ec2::23",
    "fd00:a9fe:a9fe::1",
    "fd20:ce::254",
    "fd00:c1::a9fe:a9fe",
    "100.100.100.200",
    "168.63.129.16",
];

/// The systemd unit that mounts the kind's runtime root (C115(2)): the
/// escaped form of [`RUN_ROOT`].
pub const RUN_ROOT_UNIT: &str = "run-openseat\\x2dctr.mount";
/// The runtime root's total size. What lies there per container: the
/// shim's exit record and its temporary twin (2 x 4 KiB); the environment
/// file (at most 1 MiB) only while a container starts, before the shim
/// removes it; directories and sockets take no blocks. At the largest
/// counts of 4.3-D (51,001 containers: 50,001 space ids and 1,000 build
/// ids) that is 51,001 x 8 KiB = 399 MiB, plus 64 environment files at
/// once = 64 MiB: 463 MiB, rounded up to 512 MiB. A tmpfs takes memory
/// only as it is written, and each page is charged to the writer's
/// control group, so a container's memory limit also bounds what it
/// writes there.
pub const RUN_ROOT_SIZE_MIB: u64 = 512;
/// The runtime root's inodes. Per container at most 9: `i/<id>`, `env`,
/// `exit` and its temporary twin, the shim's socket, `h/<id>` and its
/// socket, `b/<build>` and its socket. 51,001 x 9 = 459,009; doubled and
/// rounded up to a power of two.
pub const RUN_ROOT_INODES: u64 = 1_048_576;
/// The per-user hard limit on blocks, where the kernel's tmpfs has user
/// quotas. The default applies to every user alike, the Hub's user too,
/// which owns every directory and every environment file there: its need
/// sets the limit. That need is 64 environment files of 1 MiB at once;
/// half as much again leaves room for anything else of the Hub's. A
/// space can then use at most 96 MiB, under a fifth of the size.
pub const RUN_ROOT_USER_MIB: u64 = 96;
/// The per-user hard limit on inodes: the Hub's three directories per
/// container (153,003 at the largest counts) and 64 environment files,
/// 153,067, with a quarter more: 196,608 (1.5 x 2^17). A space can use at
/// most 19% of the inodes.
pub const RUN_ROOT_USER_INODES: u64 = 196_608;
/// The shim, mounted read-only into every container (C82).
pub const SHIM_PATH: &str = "/usr/lib/openseat/shim";
/// The system-call filter of every container (C101).
pub const SECCOMP_PATH: &str = "/usr/lib/openseat/seccomp.json";
/// The kind's tree on disk (C89).
pub const DATA_ROOT: &str = "/var/lib/openseat-podman";
/// The kind's tree of runtime directories (C89).
pub const RUN_ROOT: &str = "/run/openseat-ctr";
/// The set-up's own `tmpfiles.d` file, which makes [`TREE_MODES`].
pub const TMPFILES_FILE: &str = "/etc/tmpfiles.d/openseat-podman.conf";
/// Container-side ids of spaces, inclusive (`[backends.podman] space_uids`).
pub const DEFAULT_SPACE_UIDS: (u32, u32) = (10000, 60000);
/// Container-side ids of running builds, inclusive (`build_uids`).
pub const DEFAULT_BUILD_UIDS: (u32, u32) = (9000, 9999);
/// How many subordinate user and group ids the runtime user gets (C70).
pub const SUBID_COUNT: u32 = 65536;
/// Where the set-up starts to look for a free subordinate range: the
/// range starts at this number plus a multiple of [`SUBID_COUNT`] (C70).
pub const SUBID_FLOOR: u32 = 1_000_000;
/// The tag that keeps an image a stored version needs (C81).
pub const KEEP_TAG_PREFIX: &str = "localhost/openseat/keep:";
/// The Podman version every experiment ran on (C100). The 4.9 series is
/// accepted.
pub const TESTED_VERSION: &str = "4.9.3";

/// Who owns a path of the kind, or is its group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Party {
    /// `root`, user or group.
    Root,
    /// The Hub's user [`HUB_USER`], or its group [`HUB_GROUP`].
    Hub,
    /// The runtime user (configured, [`DEFAULT_RUNTIME_USER`] by default),
    /// or its group [`RUNTIME_GROUP`].
    Runtime,
}

impl Party {
    /// The user's name, given the configured runtime user.
    pub fn user(self, runtime_user: &str) -> &str {
        match self {
            Party::Root => "root",
            Party::Hub => HUB_USER,
            Party::Runtime => runtime_user,
        }
    }

    /// The group's name.
    pub const fn group(self) -> &'static str {
        match self {
            Party::Root => "root",
            Party::Hub => HUB_GROUP,
            Party::Runtime => RUNTIME_GROUP,
        }
    }
}

/// Every directory the set-up's `tmpfiles.d` file makes: path, owner,
/// group, mode (C89, and C70's socket directory). `check` verifies the
/// same (C106).
pub const TREE_MODES: [(&str, Party, Party, u32); 9] = [
    (SOCKET_DIR, Party::Runtime, Party::Hub, 0o750),
    (DATA_ROOT, Party::Root, Party::Root, 0o711),
    (
        "/var/lib/openseat-podman/data",
        Party::Runtime,
        Party::Runtime,
        0o700,
    ),
    // Sticky (C115(6)): the runtime user may make entries, and may not
    // rename or remove the Hub's.
    (
        "/var/lib/openseat-podman/transfer",
        Party::Hub,
        Party::Runtime,
        0o3730,
    ),
    (
        "/var/lib/openseat-podman/logs",
        Party::Hub,
        Party::Runtime,
        0o710,
    ),
    (RUN_ROOT, Party::Hub, Party::Runtime, 0o710),
    ("/run/openseat-ctr/i", Party::Hub, Party::Runtime, 0o710),
    ("/run/openseat-ctr/h", Party::Hub, Party::Runtime, 0o710),
    ("/run/openseat-ctr/b", Party::Hub, Party::Runtime, 0o710),
];

/// The kind's directories, from its two roots (C89).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trees {
    /// `data`: spaces, bundles, environments and runs, the runtime's.
    pub data: PathBuf,
    /// `transfer`: the Hub's operation directories (C90).
    pub transfer: PathBuf,
    /// `logs`: the log files the containers append to (C96).
    pub logs: PathBuf,
    /// `i`: runtime directories of instances and runs.
    pub run_i: PathBuf,
    /// `h`: the Hub socket's directories.
    pub run_h: PathBuf,
    /// `b`: the build proxies' directories.
    pub run_b: PathBuf,
}

impl Trees {
    /// The trees under other roots: for tests.
    pub fn at(data_root: &Path, run_root: &Path) -> Self {
        Self {
            data: data_root.join("data"),
            transfer: data_root.join("transfer"),
            logs: data_root.join("logs"),
            run_i: run_root.join("i"),
            run_h: run_root.join("h"),
            run_b: run_root.join("b"),
        }
    }
}

impl Default for Trees {
    /// The trees under [`DATA_ROOT`] and [`RUN_ROOT`].
    fn default() -> Self {
        Self::at(Path::new(DATA_ROOT), Path::new(RUN_ROOT))
    }
}

/// The runtime root as the kernel has it mounted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunRootMount {
    /// The size limit, in bytes; at most this when the kernel shows none.
    pub size: u64,
    /// The inode limit; at most this when the kernel shows none.
    pub inodes: u64,
    /// Whether the mount has user quotas (`usrquota`) with both per-user
    /// limits, each no larger than the set-up's. Without them one space
    /// can fill the root for the others: 4.3-F warns.
    pub user_quota: bool,
}

/// What 4.3-F checks at start (C115(2)): the last mount at `run_root` in
/// `/proc/self/mountinfo` (its bytes, as read: a mount point elsewhere
/// whose name is not UTF-8 does not stop the check) is a tmpfs of its
/// own: the root of its file system, a file system mounted nowhere else
/// (so not a bind of the whole of another tmpfs, such as the host's
/// `/run`), `nosuid`, `nodev` and `noexec`, with a size limit and an
/// inode limit no larger than the set-up's. Says what is wrong otherwise.
///
/// The kernel leaves `size=` and `nr_inodes=` out where they equal its
/// defaults, half of the memory's pages. A missing one is then taken as
/// that default, from `meminfo` (the text of `/proc/meminfo`): for the
/// inodes an upper bound, with pages of 4 KiB, the smallest Linux has.
pub fn check_run_root_mount(
    mountinfo: &[u8],
    meminfo: &str,
    run_root: &Path,
) -> Result<RunRootMount, String> {
    let root = run_root.to_str().unwrap_or_default();
    let lines: Vec<String> = mountinfo
        .split(|b| *b == b'\n')
        .map(|l| String::from_utf8_lossy(l).into_owned())
        .collect();
    let point = |l: &str| l.split(' ').nth(4).map(unescape_mount);
    let line = lines
        .iter()
        .rfind(|l| point(l) == Some(root.to_owned()))
        .ok_or_else(|| {
            format!(
                "{root} is not a mount point: the host's /run would hold what containers write; \
                 run the set-up again (openseat-hub containers setup --print)"
            )
        })?;
    let fields: Vec<&str> = line.split(' ').collect();
    let dash = fields.iter().position(|f| *f == "-").ok_or_else(|| {
        format!("cannot read the mount of {root} in /proc/self/mountinfo: {line}")
    })?;
    if fields.get(3).copied() != Some("/") {
        return Err(format!(
            "{root} is a bind mount of {} of another file system, not a tmpfs of its own \
             ({RUN_ROOT_UNIT})",
            fields.get(3).copied().unwrap_or_default()
        ));
    }
    // F4: the same file system at another mount point is a bind of the
    // whole of another mount, or bound elsewhere itself.
    let device = fields.get(2).copied().unwrap_or_default();
    if let Some(other) = lines
        .iter()
        .filter(|l| l.split(' ').nth(2) == Some(device))
        .filter_map(|l| point(l))
        .find(|p| p != root)
    {
        return Err(format!(
            "the file system at {root} is also mounted at {other}: not a tmpfs of its own \
             ({RUN_ROOT_UNIT})"
        ));
    }
    let mount_options = fields.get(5).copied().unwrap_or_default();
    let fstype = fields.get(dash + 1).copied().unwrap_or_default();
    let super_options = fields.get(dash + 3).copied().unwrap_or_default();
    if fstype != "tmpfs" {
        return Err(format!(
            "{root} is a {fstype} mount, not the set-up's tmpfs ({RUN_ROOT_UNIT})"
        ));
    }
    for flag in ["nosuid", "nodev", "noexec"] {
        if !mount_options.split(',').any(|o| o == flag) {
            return Err(format!("the tmpfs at {root} is mounted without {flag}"));
        }
    }
    let option = |name: &str| {
        super_options
            .split(',')
            .find_map(|o| o.strip_prefix(name)?.strip_prefix('='))
    };
    // Half of the memory: the kernel's default for both limits.
    let half_memory = || {
        meminfo
            .lines()
            .find_map(|l| l.strip_prefix("MemTotal:"))
            .and_then(|v| v.trim().strip_suffix("kB"))
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|kib| kib * 1024 / 2)
            .ok_or_else(|| {
                format!(
                    "the tmpfs at {root} shows no size or inode limit, and /proc/meminfo \
                     gives no MemTotal to tell the kernel's default"
                )
            })
    };
    let size = match option("size") {
        Some(text) => parse_size(text)
            .filter(|s| *s > 0)
            .ok_or_else(|| format!("the tmpfs at {root} has no size limit ({text})"))?,
        None => half_memory()?,
    };
    let inodes = match option("nr_inodes") {
        Some(text) => parse_size(text)
            .filter(|n| *n > 0)
            .ok_or_else(|| format!("the tmpfs at {root} has no inode limit ({text})"))?,
        None => half_memory()? / 4096,
    };
    if size > RUN_ROOT_SIZE_MIB << 20 || inodes > RUN_ROOT_INODES {
        return Err(format!(
            "the tmpfs at {root} is larger than the set-up makes it ({size} bytes, {inodes} \
             inodes; at most {RUN_ROOT_SIZE_MIB} MiB and {RUN_ROOT_INODES} inodes)"
        ));
    }
    let mut user_quota = super_options.split(',').any(|o| o == "usrquota");
    if user_quota {
        let blocks = option("usrquota_block_hardlimit").and_then(parse_size);
        let files = option("usrquota_inode_hardlimit").and_then(parse_size);
        match (blocks, files) {
            (Some(b), Some(f)) if b > 0 && f > 0 => {
                if b > RUN_ROOT_USER_MIB << 20 || f > RUN_ROOT_USER_INODES {
                    return Err(format!(
                        "the tmpfs at {root} lets each user have more than the set-up's \
                         limits ({b} bytes, {f} inodes; at most {RUN_ROOT_USER_MIB} MiB and \
                         {RUN_ROOT_USER_INODES} inodes)"
                    ));
                }
            }
            // Quotas on, without a limit for each user: as without them.
            _ => user_quota = false,
        }
    }
    Ok(RunRootMount {
        size,
        inodes,
        user_quota,
    })
}

/// A path field of mountinfo, with its octal escapes undone.
fn unescape_mount(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && let Ok(v) = u8::from_str_radix(&field[i + 1..i + 4], 8)
        {
            out.push(v);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A number as the kernel shows a tmpfs option: plain, or with `k`, `m`
/// or `g`.
fn parse_size(text: &str) -> Option<u64> {
    let (digits, shift) = match text.as_bytes().last()? {
        b'k' | b'K' => (&text[..text.len() - 1], 10),
        b'm' | b'M' => (&text[..text.len() - 1], 20),
        b'g' | b'G' => (&text[..text.len() - 1], 30),
        _ => (text, 0),
    };
    digits.parse::<u64>().ok()?.checked_mul(1 << shift)
}

/// The addresses of `addresses` that the address rules do not deny.
/// `denied` is the text of `systemctl show --property=IPAddressDeny
/// --value` of `user@<uid>.service`; `allowed` that of `IPAddressAllow`
/// of that unit and of every slice above it, up to `-.slice`, joined
/// (entries `ADDRESS/PREFIX`, separated by spaces). An allow list on a
/// slice opens what the deny lists of the units below it hold
/// (systemd.resource-control(5)). One on the manager's unit alone opens
/// nothing while the set-up's rules are also on its slice, whose own
/// filter still denies; counting it too is stricter than needed, and
/// fails closed. So an address counts as denied only when a deny entry
/// holds it and no allow entry does. Loopback and
/// unspecified addresses are left out, as the set-up leaves them out. For
/// 4.3-F's warning at start, and its refusal before a start with an
/// allowed network (C92): an address added since the rules were printed,
/// or opened again by an allow list. Give it the host's addresses and
/// [`METADATA_ADDRESSES`].
pub fn uncovered_addresses(denied: &str, allowed: &str, addresses: &[IpAddr]) -> Vec<IpAddr> {
    let deny = entries(denied);
    let allow = entries(allowed);
    addresses
        .iter()
        .copied()
        .filter(|a| !a.is_loopback() && !a.is_unspecified())
        .filter(|a| {
            !deny.iter().any(|(net, prefix)| contains(*net, *prefix, *a))
                || allow
                    .iter()
                    .any(|(net, prefix)| contains(*net, *prefix, *a))
        })
        .collect()
}

/// The entries of an allow list (`systemctl show --property=IPAddressAllow
/// --value`, as for [`uncovered_addresses`]) that open what a deny list
/// denies: each that shares an address with an entry of `denied`, or that
/// cannot be read. [`DNS_ADDRESS`], which the set-up allows itself, is
/// left out. The set-up refuses to finish while one is there, and so
/// should 4.3-F.
pub fn allowed_against_rules(denied: &str, allowed: &str) -> Vec<String> {
    let deny = entries(denied);
    allowed
        .split_whitespace()
        .filter(|e| *e != DNS_ADDRESS)
        .filter(|e| match entry(e) {
            Some((net, prefix)) => deny
                .iter()
                .any(|(d, q)| contains(*d, (*q).min(prefix), net)),
            None => true,
        })
        .map(str::to_owned)
        .collect()
}

/// The entries of a list as `systemctl show` prints it; an entry that
/// cannot be read is left out.
fn entries(shown: &str) -> Vec<(IpAddr, u32)> {
    shown.split_whitespace().filter_map(entry).collect()
}

fn entry(e: &str) -> Option<(IpAddr, u32)> {
    let (a, p) = e.split_once('/').unwrap_or((e, ""));
    let address: IpAddr = a.parse().ok()?;
    let full = if address.is_ipv4() { 32 } else { 128 };
    let prefix = if p.is_empty() { full } else { p.parse().ok()? };
    (prefix <= full).then_some((address, prefix))
}

fn contains(net: IpAddr, prefix: u32, address: IpAddr) -> bool {
    match (net, address) {
        (IpAddr::V4(n), IpAddr::V4(a)) => {
            let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
            u32::from(n) & mask == u32::from(a) & mask
        }
        (IpAddr::V6(n), IpAddr::V6(a)) => {
            let mask = u128::MAX.checked_shl(128 - prefix).unwrap_or(0);
            u128::from(n) & mask == u128::from(a) & mask
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tree_table_is_the_trees_and_the_socket_directory() {
        let trees = Trees::default();
        let mut expected = vec![
            PathBuf::from(SOCKET_DIR),
            PathBuf::from(DATA_ROOT),
            trees.data,
            trees.transfer,
            trees.logs,
            PathBuf::from(RUN_ROOT),
            trees.run_i,
            trees.run_h,
            trees.run_b,
        ];
        let mut listed: Vec<PathBuf> = TREE_MODES.iter().map(|t| PathBuf::from(t.0)).collect();
        expected.sort();
        listed.sort();
        assert_eq!(listed, expected);
        assert_eq!(
            Path::new(DEFAULT_SOCKET).parent(),
            Some(Path::new(SOCKET_DIR))
        );
    }

    #[test]
    fn the_modes_are_those_of_c89() {
        let mode = |p: &str| {
            TREE_MODES
                .iter()
                .find(|t| t.0 == p)
                .map(|t| (t.1, t.2, t.3))
        };
        assert_eq!(mode(DATA_ROOT), Some((Party::Root, Party::Root, 0o711)));
        // Sticky and set-gid (C115(6)).
        assert_eq!(
            mode("/var/lib/openseat-podman/transfer"),
            Some((Party::Hub, Party::Runtime, 0o3730))
        );
        assert_eq!(mode(SOCKET_DIR), Some((Party::Runtime, Party::Hub, 0o750)));
        // Nobody else enters any of them.
        assert!(
            TREE_MODES
                .iter()
                .all(|t| t.3 & 0o007 == 0 || t.0 == DATA_ROOT)
        );
        assert_eq!(Party::Runtime.user("x"), "x");
        assert_eq!(Party::Runtime.group(), RUNTIME_GROUP);
    }

    #[test]
    fn nothing_is_inside_the_package_paths() {
        for (path, ..) in TREE_MODES {
            for package in ["/var/lib/openseat", "/run/openseat", "/etc/openseat"] {
                assert!(!Path::new(path).starts_with(package), "{path}");
            }
        }
    }

    /// E12: the unit's name is the runtime root as systemd escapes a path
    /// (systemd.unit(5), "String Escaping for Inclusion in Unit Names").
    #[test]
    fn the_mount_units_name_is_the_escaped_run_root() {
        fn escape_path(path: &str) -> String {
            let trimmed = path.trim_matches('/');
            let mut out = String::new();
            for (i, b) in trimmed.bytes().enumerate() {
                match b {
                    b'/' => out.push('-'),
                    b'.' if i == 0 => out.push_str("\\x2e"),
                    b if b.is_ascii_alphanumeric() || b == b':' || b == b'_' || b == b'.' => {
                        out.push(b as char)
                    }
                    b => out.push_str(&format!("\\x{b:02x}")),
                }
            }
            out
        }
        assert_eq!(escape_path("/run/a-b/c"), "run-a\\x2db-c");
        assert_eq!(format!("{}.mount", escape_path(RUN_ROOT)), RUN_ROOT_UNIT);
    }

    #[test]
    fn the_canary_is_the_setup_version() {
        assert_eq!(CONF_CANARY_VALUE, SETUP_VERSION.to_string());
    }

    #[test]
    fn every_metadata_address_is_denied() {
        let probes: Vec<IpAddr> = METADATA_ADDRESSES
            .iter()
            .map(|a| a.parse().unwrap())
            .collect();
        assert!(uncovered_addresses(&DENIED_RANGES.join(" "), "", &probes).is_empty());
        // With the link-local ranges alone, every other one is reachable
        // (C115(5), E1).
        let old = uncovered_addresses("169.254.0.0/16 fe80::/10", "", &probes);
        assert_eq!(old.len(), 7, "{old:?}");
        // Each documented endpoint is its own entry.
        for address in [
            "fd00:ec2::254",
            "fd00:ec2::23",
            "fd00:a9fe:a9fe::1",
            "fd20:ce::254",
            "fd00:c1::a9fe:a9fe",
            "100.100.100.200",
            "168.63.129.16",
        ] {
            let without: Vec<&str> = DENIED_RANGES
                .iter()
                .copied()
                .filter(|r| !r.starts_with(&format!("{address}/")))
                .collect();
            assert_eq!(without.len(), DENIED_RANGES.len() - 1, "{address}");
            assert_eq!(
                uncovered_addresses(&without.join(" "), "", &probes),
                vec![address.parse::<IpAddr>().unwrap()]
            );
        }
    }

    /// E2: an allow list on the unit or on a slice above it opens what the
    /// deny list holds; the set-up's own DNS address does not count.
    #[test]
    fn an_allow_list_opens_what_the_rules_deny() {
        let denied = format!("{} 10.1.2.3/32", DENIED_RANGES.join(" "));
        let host: Vec<IpAddr> = vec!["10.1.2.3".parse().unwrap()];
        assert!(uncovered_addresses(&denied, DNS_ADDRESS, &host).is_empty());
        // A site's egress policy on user.slice.
        let site = "169.254.1.1/32 10.0.0.0/8 127.0.0.0/8 ::1/128";
        assert_eq!(uncovered_addresses(&denied, site, &host), host);
        assert_eq!(
            allowed_against_rules(&denied, site),
            vec!["10.0.0.0/8".to_owned()]
        );
        // `any`, as systemd shows it, opens everything; a metadata range.
        assert_eq!(
            allowed_against_rules(&denied, "0.0.0.0/0 ::/0"),
            vec!["0.0.0.0/0".to_owned(), "::/0".to_owned()]
        );
        assert_eq!(
            allowed_against_rules(&denied, "169.254.169.0/24 fd00::/8"),
            vec!["169.254.169.0/24".to_owned(), "fd00::/8".to_owned()]
        );
        let metadata: Vec<IpAddr> = METADATA_ADDRESSES
            .iter()
            .map(|a| a.parse().unwrap())
            .collect();
        assert_eq!(uncovered_addresses(&denied, "fd00::/8", &metadata).len(), 5);
        // Loopback and other networks do not touch the rules; a form that
        // cannot be read is refused.
        assert!(allowed_against_rules(&denied, "127.0.0.0/8 ::1/128 192.0.2.0/24").is_empty());
        assert!(allowed_against_rules(&denied, DNS_ADDRESS).is_empty());
        assert_eq!(
            allowed_against_rules(&denied, "x/8"),
            vec!["x/8".to_owned()]
        );
    }

    #[test]
    fn an_address_added_since_the_rules_is_named() {
        let shown = "169.254.0.0/16 fe80::/10 192.0.2.10/32 2001:db8::5/128";
        let now: Vec<IpAddr> = [
            "127.0.0.1",
            "192.0.2.10",
            "192.0.2.11",
            "2001:db8::5",
            "2001:db8::6",
            "::1",
        ]
        .iter()
        .map(|a| a.parse().unwrap())
        .collect();
        let missing = uncovered_addresses(shown, "", &now);
        assert_eq!(
            missing,
            vec![
                "192.0.2.11".parse::<IpAddr>().unwrap(),
                "2001:db8::6".parse().unwrap()
            ]
        );
        assert!(uncovered_addresses("192.0.2.0/24", "", &now[1..3]).is_empty());
        assert_eq!(uncovered_addresses("", "", &now[1..2]).len(), 1);
    }

    const TMPFS: &str = "36 25 0:32 / /run rw,nosuid,nodev,noexec,relatime shared:5 - tmpfs tmpfs rw,size=401096k,mode=755\n\
        90 36 0:50 / /run/openseat-ctr rw,nosuid,nodev,noexec,relatime shared:40 - tmpfs tmpfs rw,size=524288k,nr_inodes=1048576,mode=710,usrquota,usrquota_block_hardlimit=100663296,usrquota_inode_hardlimit=196608\n";
    /// 1 GiB of memory: the kernel's default size is 512 MiB.
    const SMALL: &str = "MemTotal:        1048576 kB\nMemFree:          524288 kB\n";
    const LARGE: &str = "MemTotal:       16777216 kB\n";

    #[test]
    fn the_run_root_must_be_a_bounded_tmpfs_of_its_own() {
        let root = Path::new(RUN_ROOT);
        let got = check_run_root_mount(TMPFS.as_bytes(), LARGE, root).unwrap();
        assert_eq!(
            got,
            RunRootMount {
                size: 512 << 20,
                inodes: RUN_ROOT_INODES,
                user_quota: true
            }
        );
        let no_quota = TMPFS.replace(
            ",usrquota,usrquota_block_hardlimit=100663296,usrquota_inode_hardlimit=196608",
            "",
        );
        assert_ne!(no_quota, TMPFS);
        assert!(
            !check_run_root_mount(no_quota.as_bytes(), LARGE, root)
                .unwrap()
                .user_quota
        );
        // Only /run: the host's file system.
        let only_run = TMPFS.lines().next().unwrap();
        assert!(
            check_run_root_mount(only_run.as_bytes(), LARGE, root)
                .unwrap_err()
                .contains("not a mount point")
        );
        // E7: user quotas count only with both limits, each within the
        // set-up's.
        for (from, to) in [
            (",usrquota_block_hardlimit=100663296", ""),
            (",usrquota_inode_hardlimit=196608", ""),
        ] {
            let text = TMPFS.replace(from, to);
            assert_ne!(text, TMPFS);
            assert!(
                !check_run_root_mount(text.as_bytes(), LARGE, root)
                    .unwrap()
                    .user_quota
            );
        }
        // A missing limit is the kernel's default: half the memory.
        let defaults = TMPFS.replace("size=524288k,nr_inodes=1048576,", "");
        assert_ne!(defaults, TMPFS);
        let got = check_run_root_mount(defaults.as_bytes(), SMALL, root).unwrap();
        assert_eq!((got.size, got.inodes), (512 << 20, 131_072));
        for (meminfo, said) in [(LARGE, "larger"), ("", "no MemTotal")] {
            let err = check_run_root_mount(defaults.as_bytes(), meminfo, root).unwrap_err();
            assert!(err.contains(said), "{said}: {err}");
        }
        for (from, to, said) in [
            ("nr_inodes=1048576,", "", "larger"),
            ("size=524288k,", "", "larger"),
            ("nr_inodes=1048576", "nr_inodes=0", "no inode limit"),
            (
                "usrquota_block_hardlimit=100663296",
                "usrquota_block_hardlimit=1g",
                "each user",
            ),
            (
                "usrquota_inode_hardlimit=196608",
                "usrquota_inode_hardlimit=200000",
                "each user",
            ),
            // A bind mount of a directory of another tmpfs (E7).
            (
                "90 36 0:50 / /run/openseat-ctr",
                "90 36 0:50 /x /run/openseat-ctr",
                "bind mount",
            ),
            ("size=524288k", "size=0", "no size limit"),
            ("size=524288k", "size=2g", "larger"),
            ("noexec,relatime shared:40", "relatime shared:40", "noexec"),
            (
                "- tmpfs tmpfs rw,size=524288k",
                "- ext4 /dev/sda1 rw,size=524288k",
                "ext4",
            ),
        ] {
            let text = TMPFS.replace(from, to);
            assert_ne!(text, TMPFS, "{from}");
            let err = check_run_root_mount(text.as_bytes(), LARGE, root).unwrap_err();
            assert!(err.contains(said), "{said}: {err}");
        }
        // A later mount over it counts, not the first.
        let over =
            format!("{TMPFS}99 90 8:1 / /run/openseat-ctr rw,relatime - ext4 /dev/sda1 rw\n");
        assert!(check_run_root_mount(over.as_bytes(), LARGE, root).is_err());
        // F4: a bind of the whole of the host's /run has the root field
        // `/`, and passes every other test on a small host.
        let bind_run = TMPFS.replace(
            "90 36 0:50 / /run/openseat-ctr rw,nosuid,nodev,noexec,relatime shared:40 - tmpfs tmpfs rw,size=524288k,nr_inodes=1048576,mode=710",
            "90 36 0:32 / /run/openseat-ctr rw,nosuid,nodev,noexec,relatime shared:5 - tmpfs tmpfs rw,size=401096k,mode=755",
        );
        assert_ne!(bind_run, TMPFS);
        let err = check_run_root_mount(bind_run.as_bytes(), SMALL, root).unwrap_err();
        assert!(err.contains("also mounted at /run"), "{err}");
        // The runtime root bound elsewhere as a whole is refused too; the
        // same mount stacked on its own point is not.
        let elsewhere = format!(
            "{TMPFS}91 36 0:50 / /mnt/x rw,nosuid,nodev,noexec - tmpfs tmpfs rw,size=524288k\n"
        );
        assert!(check_run_root_mount(elsewhere.as_bytes(), LARGE, root).is_err());
        // A mount point elsewhere whose name is not UTF-8 changes nothing.
        let mut odd = TMPFS.as_bytes().to_vec();
        odd.extend_from_slice(b"92 36 0:60 / /home/u/\xff\xfe rw,nosuid,nodev - fuse.x x rw\n");
        assert!(std::str::from_utf8(&odd).is_err());
        assert_eq!(
            check_run_root_mount(&odd, LARGE, root).unwrap(),
            check_run_root_mount(TMPFS.as_bytes(), LARGE, root).unwrap()
        );
        assert_eq!(unescape_mount("/run/a\\040b"), "/run/a b");
        assert_eq!(parse_size("100663296"), Some(96 << 20));
        assert_eq!(parse_size("64m"), Some(64 << 20));
    }
}
