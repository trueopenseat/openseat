//! The constants of the `podman` kind (stage 4, piece 4.3-E): where its
//! socket, its trees and its files are, who owns them, and the defaults of
//! its configuration.
//!
//! Nothing here changes a path of the package or of the `systemd` kind
//! (C88): [`crate::paths::Layout`] is unchanged. Everything below is made by
//! the set-up script that `openseat-hub containers setup --print` prints,
//! which root runs once (C70, C89).

use crate::paths::lexical;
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
/// when the recorded version differs (C83). Version 2 makes the directory
/// of the entry's volumes ([`volumes_root`], GX-27).
pub const SETUP_VERSION: u32 = 2;
/// The oldest set-up this release works with (DL-18). Version 1 has no
/// volumes; everything else works as with version 2.
pub const OLDEST_SETUP_VERSION: u32 = 1;
/// The first set-up that has volumes.
pub const VOLUMES_SETUP_VERSION: u32 = 2;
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
/// The canary's value: the version of [`CONTAINERS_CONF`]'s own content,
/// which is not [`SETUP_VERSION`]. Bump it only when what that file sets
/// changes. A container keeps the value it was made with and is compared
/// with this one, so another value here would turn every container that
/// runs into one that is not the Hub's plan; and the set-up would write the
/// file again and stop Podman's API service.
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
/// Container-side group ids of volumes, inclusive (`volume_gids`), when
/// the entry gives none (GX-27).
pub const DEFAULT_VOLUME_GIDS: (u32, u32) = (61000, 61999);
/// The directory of the volumes of every `podman` entry in
/// `storage.volumes_dir`; each entry has one directory in it.
pub const VOLUMES_KIND_DIR: &str = "podman";
/// The command that prints the set-up, as every message and the documents
/// give it.
pub const PRINT_SETUP: &str = "openseat-hub containers setup --print > podman-setup.sh";
/// How many subordinate user and group ids the runtime user gets (C70).
pub const SUBID_COUNT: u32 = 65536;
/// Where the set-up starts to look for a free subordinate range: the
/// range starts at this number plus a multiple of [`SUBID_COUNT`] (C70).
pub const SUBID_FLOOR: u32 = 1_000_000;
/// The old form of the tag that keeps an image a stored version needs
/// (C81). Since C144 the tag also names the installation:
/// `localhost/openseat/keep/<installation>:<id>`; a recorded tag of this
/// form is replaced at the next start.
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

/// The paths of the package and of the helper, and the system's own,
/// that the socket's directory may neither be nor hold nor be inside.
pub const NOT_FOR_THE_SOCKET: &[&str] = &[
    "/etc",
    "/usr",
    "/proc",
    "/sys",
    "/dev",
    "/var/lib/openseat",
    "/run/openseat",
    "/run/openseat-helper",
    "/run/openseat-pam",
    "/run/openseat-netns",
    "/run/userdb",
    "/run/user",
    "/run/systemd",
    DATA_ROOT,
    RUN_ROOT,
    RUNTIME_HOME,
];

/// The first name of the socket's directory (C115(3)): the set-up gives
/// that directory to the runtime user, and the undo removes it, so it may
/// only be one of the Hub's own names.
pub const SOCKET_DIR_PREFIX: &str = "openseat-";

/// The rules of a `podman` entry's settings that the set-up applies, and
/// the configuration with it when the file is read (C125(3), C123(8)): a
/// runtime user of its own, a socket in a directory of its own under
/// `/run`, a version as Podman writes it. The same functions serve the
/// configuration, the printed set-up and the kind: none of them reads the
/// host. Says what is wrong.
pub fn check_settings(
    socket: &Path,
    runtime_user: &str,
    accept_version: Option<&str>,
) -> Result<(), String> {
    check_runtime_user(runtime_user)?;
    check_socket(socket)?;
    if let Some(version) = accept_version {
        check_accept_version(version)?;
    }
    Ok(())
}

/// A user name the set-up may create: a lower-case system name, not
/// root's, not the Hub's and not `nobody` (C70).
pub fn check_runtime_user(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_');
    let rest_ok = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c));
    if !first_ok || !rest_ok || name.len() > 32 {
        return Err(format!(
            "the runtime user {name:?} is not a plain user name: a lower-case letter or `_`, \
             then letters, digits, `_` and `-`, at most 32 characters"
        ));
    }
    if name == "root" || name == HUB_USER || name == "nobody" {
        return Err(format!(
            "the runtime user may not be `{name}`: it must be a user of its own (C70)"
        ));
    }
    Ok(())
}

/// The path as text, when it is absolute and made of plain names only:
/// no `.` or `..`, no empty name, at most 200 bytes.
pub fn plain_path<'a>(path: &'a Path, what: &str) -> Result<&'a str, String> {
    let refused = || {
        format!(
            "{what} {} is not a plain absolute path: only letters, digits, `.`, `_` and `-` \
             in each name, no `.` or `..`, no empty name",
            path.display()
        )
    };
    let text = path.to_str().ok_or_else(refused)?;
    let Some(rest) = text.strip_prefix('/') else {
        return Err(refused());
    };
    if text.len() > 200
        || rest.split('/').any(|name| {
            name.is_empty()
                || name == "."
                || name == ".."
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        })
    {
        return Err(refused());
    }
    Ok(text)
}

/// The socket's directory: the parent of the socket.
pub fn socket_dir(socket: &Path) -> &Path {
    socket.parent().unwrap_or(Path::new("/"))
}

/// A socket the set-up can give the runtime user: a plain path in a
/// directory of its own directly under `/run` whose name starts with
/// [`SOCKET_DIR_PREFIX`], apart from [`NOT_FOR_THE_SOCKET`]. Rootful
/// Podman's `/run/podman/podman.sock` is refused by the first rule.
pub fn check_socket(socket: &Path) -> Result<(), String> {
    let text = plain_path(socket, "the runtime's socket")?;
    let dir = socket_dir(socket);
    let parts: Vec<_> = dir.components().collect();
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    if parts.len() != 3
        || !dir.starts_with("/run")
        || !name.starts_with(SOCKET_DIR_PREFIX)
        || name.len() == SOCKET_DIR_PREFIX.len()
    {
        return Err(format!(
            "the runtime's socket {text} is not in a directory of its own directly under /run \
             whose name starts with `{SOCKET_DIR_PREFIX}`, such as {DEFAULT_SOCKET}: the set-up \
             gives that directory to the runtime user, and the undo removes it"
        ));
    }
    for other in NOT_FOR_THE_SOCKET {
        let other = Path::new(other);
        if dir.starts_with(other) || other.starts_with(dir) {
            return Err(format!(
                "the runtime's socket {text} is in {}, which is or holds {}; give it a \
                 directory of its own, such as {DEFAULT_SOCKET}",
                dir.display(),
                other.display()
            ));
        }
    }
    Ok(())
}

/// A version as Podman writes it: a digit first, then letters, digits and
/// `.+~-`, at most 40 characters.
pub fn check_accept_version(version: &str) -> Result<(), String> {
    let fine = !version.is_empty()
        && version.len() <= 40
        && version.starts_with(|c: char| c.is_ascii_digit())
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".+~-".contains(c));
    if fine {
        Ok(())
    } else {
        Err(format!(
            "accept_version {version:?} is not a version as Podman writes it, such as \"5.4.2\""
        ))
    }
}

/// The kind's own directories (C89): its trees, the socket's directory and
/// the runtime user's home.
pub fn kind_dirs(socket: &Path) -> [&Path; 4] {
    [
        Path::new(DATA_ROOT),
        Path::new(RUN_ROOT),
        socket_dir(socket),
        Path::new(RUNTIME_HOME),
    ]
}

/// The rule that keeps the parties apart (C89), as the paths are written:
/// no directory of the Hub's (its data, its keys, its run directory) is
/// inside one of the kind's or holds one, and none has `..`. The printed
/// set-up and the kind also compare the paths as the host resolves them.
pub fn check_apart_as_written(hub: &[&Path], socket: &Path) -> Result<(), String> {
    for h in hub {
        if !h.is_absolute()
            || h.components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(format!(
                "{} is not an absolute path without `..`",
                h.display()
            ));
        }
        for k in kind_dirs(socket) {
            if h.starts_with(k) || k.starts_with(h) {
                return Err(apart_refusal(h, k));
            }
        }
    }
    Ok(())
}

/// The refusal of two directories inside one another.
pub fn apart_refusal(hub: &Path, kind: &Path) -> String {
    format!(
        "the Hub's directory {} and the podman kind's {} are inside one another; move the \
         Hub's (server.data_dir, server.keys_dir) elsewhere",
        hub.display(),
        kind.display()
    )
}

/// Container-side ids no range may hold (C125(2)): those images commonly
/// give their own system users, and `nobody`'s.
pub const RESERVED_UIDS_BELOW: u32 = 1000;
/// `nobody`'s id in most images, which no range may hold (C125(2)).
pub const NOBODY_UID: u32 = 65534;

/// A range of container-side ids a configuration may give: inside 1000 to
/// 65535 and without 65534 (C125(2)).
pub fn check_uid_range(first: u32, last: u32) -> Result<(), String> {
    if first < RESERVED_UIDS_BELOW || last > 65_535 || first > last {
        return Err(format!(
            "[{first}, {last}] must lie within {RESERVED_UIDS_BELOW} to 65535, the first not \
             greater than the last: images give the ids below {RESERVED_UIDS_BELOW} to their own \
             system users"
        ));
    }
    if (first..=last).contains(&NOBODY_UID) {
        return Err(format!(
            "[{first}, {last}] holds {NOBODY_UID}, `nobody` in most images; end the range \
             below it"
        ));
    }
    Ok(())
}

/// The container-side id the kind's probes run as: one in neither range,
/// below 65,534 (`nobody`) and from 1000, the highest such whose id below
/// (the peer probe's "other space", C134(6), F20) is in neither range
/// either. `None` when the two ranges leave no such pair.
pub fn probe_id(space_uids: (u32, u32), build_uids: (u32, u32)) -> Option<u32> {
    let held = |id: u32| {
        (space_uids.0..=space_uids.1).contains(&id) || (build_uids.0..=build_uids.1).contains(&id)
    };
    (RESERVED_UIDS_BELOW + 1..NOBODY_UID)
        .rev()
        .find(|id| !held(*id) && !held(*id - 1))
}

/// A range of container-side group ids for volumes, beside the entry's
/// other two (GX-27): inside 1000 to 65535, without 65534, and apart from
/// the ids of spaces, of builds and of the probes, since a container with
/// one of those would be in the group of a volume.
pub fn check_volume_gids(
    (first, last): (u32, u32),
    space_uids: (u32, u32),
    build_uids: (u32, u32),
) -> Result<(), String> {
    check_uid_range(first, last)?;
    let meets = |(low, high): (u32, u32)| first <= high && low <= last;
    for (name, other) in [("space_uids", space_uids), ("build_uids", build_uids)] {
        if meets(other) {
            return Err(format!(
                "[{first}, {last}] meets {name} [{}, {}]: a container would run with the group \
                 of a volume that is not its own. Give the volumes a range apart",
                other.0, other.1
            ));
        }
    }
    if let Some(probe) = probe_id(space_uids, build_uids)
        && meets((probe - 1, probe))
    {
        return Err(format!(
            "[{first}, {last}] holds an id of {} and {probe}, which the Hub's probe containers \
             run as. Give the volumes a range apart",
            probe - 1
        ));
    }
    Ok(())
}

/// The directory of one `podman` entry's volumes, as the configuration has
/// it: `<volumes_dir>/podman/<backend>`, the runtime user's, 0700. `Err`,
/// with what to change, when the runtime user could not reach it or it is
/// no directory for volumes alone (DL-19). As the paths are written;
/// the printed set-up and the kind also compare them as the host resolves
/// them.
pub fn volumes_root(config: &crate::config::HubConfig, backend: &str) -> Result<PathBuf, String> {
    let entry = config
        .backend(backend)
        .and_then(crate::config::BackendConfig::podman_settings)
        .ok_or_else(|| format!("the configuration has no backend `{backend}` of kind `podman`"))?;
    volumes_root_in(
        &config.server.data_dir,
        &config.server.keys_dir,
        &config.volumes_dir(),
        &entry.socket,
        backend,
    )
}

/// [`volumes_root`] from its parts: the Hub's data and key directories,
/// `storage.volumes_dir` or its default, and the runtime's socket.
pub fn volumes_root_in(
    data_dir: &Path,
    keys_dir: &Path,
    volumes_dir: &Path,
    socket: &Path,
    backend: &str,
) -> Result<PathBuf, String> {
    let root = volumes_dir.join(VOLUMES_KIND_DIR).join(backend);
    plain_path(
        &root,
        "the directory of the backend's volumes in storage.volumes_dir,",
    )?;
    if backend.is_empty() || backend.contains('/') {
        return Err(format!("`{backend}` is not the name of a backend"));
    }
    for hub in [data_dir, keys_dir] {
        let hub = lexical(hub);
        if root.starts_with(&hub) || hub.starts_with(&root) {
            return Err(volumes_inside(volumes_dir, &hub));
        }
    }
    for kind in kind_dirs(socket) {
        if root.starts_with(kind) || kind.starts_with(&root) {
            return Err(volumes_inside(volumes_dir, kind));
        }
    }
    Ok(root)
}

/// Why an entry has no volumes when `storage.volumes_dir`, or the default
/// in its place, and `other`, a directory of the Hub's or of the kind's,
/// are inside one another.
pub fn volumes_inside(volumes_dir: &Path, other: &Path) -> String {
    format!(
        "the volumes would lie in {} (`storage.volumes_dir`), and {} is not for them: Podman's \
         user cannot enter the Hub's own directories, and the set-up's undo removes the podman \
         kind's. Set `storage.volumes_dir` to a directory outside both, best a file system of \
         its own, then print the set-up again (`{PRINT_SETUP}`) and run it",
        volumes_dir.display(),
        other.display()
    )
}

/// A container-side id the store holds for a space, in use or being
/// released.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredUid {
    pub space: crate::id::SpaceId,
    pub uid: u32,
    /// The space's row is gone and its trees are being removed.
    pub releasing: bool,
}

/// The check at the kind's start (C125(2)): every stored id lies inside
/// `space_uids` and outside `build_uids`, also an id being released, whose
/// trees may still be on the host. Names each space that is not.
pub fn check_stored_uids(
    stored: &[StoredUid],
    space_uids: (u32, u32),
    build_uids: (u32, u32),
) -> Result<(), String> {
    let wrong: Vec<String> = stored
        .iter()
        .filter(|s| {
            !(space_uids.0..=space_uids.1).contains(&s.uid)
                || (build_uids.0..=build_uids.1).contains(&s.uid)
        })
        .map(|s| {
            format!(
                "{} ({}{})",
                s.space,
                s.uid,
                if s.releasing { ", being released" } else { "" }
            )
        })
        .collect();
    if wrong.is_empty() {
        return Ok(());
    }
    Err(format!(
        "the store holds container-side ids outside space_uids [{}, {}] or inside build_uids \
         [{}, {}] for these spaces: {}. A space keeps its id for as long as anything owned by \
         it is left; give space_uids back a range that holds them",
        space_uids.0,
        space_uids.1,
        build_uids.0,
        build_uids.1,
        wrong.join(", ")
    ))
}

/// The most `[[images]]` entries a configuration may have (C125(7)). At
/// each start the kind resolves every reference and examines each new
/// image id with one self-test container, one at a time inside the 24
/// places of the reserve (C116(3)); sixteen keep that walk, and the list of
/// `admin images`, short.
pub const MAX_IMAGES: usize = 16;

/// An image's reference as `docs/configuration.md` lists its forms
/// (C125(3)): a name with a tag (`registry.example/team/python:3.12`), a
/// name with a digest (`…@sha256:<64 hex>`), or an image id (64 hex, or
/// `sha256:` and 64 hex). A name is an optional registry (a host name with
/// a `.` or a port, or `localhost`) and lower-case path components. No
/// user name or password can be written in one: `@` is only the digest's
/// and `://` is no part of a name.
pub fn check_image_reference(reference: &str) -> Result<(), String> {
    let refused = || {
        format!(
            "{:?} is not an image reference of the forms the documentation lists: a name with \
             a tag, such as \"localhost/openseat/python:2026-11\", a name with a digest \
             (\"…@sha256:\" and 64 hexadecimal digits), or an image id (64 hexadecimal digits)",
            reference.escape_default().to_string()
        )
    };
    if reference.is_empty() || reference.len() > 255 {
        return Err(refused());
    }
    let id = reference.strip_prefix("sha256:").unwrap_or(reference);
    if is_hex64(id) {
        return Ok(());
    }
    let (name, ok) = if let Some((name, digest)) = reference.split_once('@') {
        let fine = digest.strip_prefix("sha256:").is_some_and(is_hex64);
        (name, fine)
    } else {
        // The tag follows the last `:` after the last `/`; a `:` before it
        // is a registry's port.
        let after_slash = reference.rfind('/').map_or(0, |at| at + 1);
        match reference[after_slash..].rfind(':') {
            Some(at) => {
                let at = after_slash + at;
                (&reference[..at], is_tag(&reference[at + 1..]))
            }
            None => (reference, false),
        }
    };
    if ok && is_image_name(name) {
        Ok(())
    } else {
        Err(refused())
    }
}

fn is_hex64(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_tag(tag: &str) -> bool {
    let bytes = tag.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && (bytes[0].is_ascii_alphanumeric() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(b))
}

/// A name: an optional registry, then one or more path components of
/// lower-case letters and digits joined by `.`, `_`, `__` or `-`s.
fn is_image_name(name: &str) -> bool {
    let mut parts: Vec<&str> = name.split('/').collect();
    if parts.len() > 1 {
        let first = parts[0];
        if first.contains('.') || first.contains(':') || first == "localhost" {
            if !is_registry(first) {
                return false;
            }
            parts.remove(0);
        }
    }
    !parts.is_empty() && parts.iter().all(|p| is_path_component(p))
}

fn is_registry(host: &str) -> bool {
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    let labels_ok = !name.is_empty()
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
    let port_ok =
        port.is_none_or(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()));
    labels_ok && port_ok
}

fn is_path_component(part: &str) -> bool {
    let bytes = part.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphanumeric() || bytes[0].is_ascii_uppercase() {
        return false;
    }
    if !bytes[bytes.len() - 1].is_ascii_alphanumeric()
        || bytes[bytes.len() - 1].is_ascii_uppercase()
    {
        return false;
    }
    let mut previous = b'a';
    let mut underscores = 0;
    for &b in bytes {
        match b {
            b'a'..=b'z' | b'0'..=b'9' => underscores = 0,
            b'_' => {
                underscores += 1;
                if underscores > 2 || previous == b'.' || previous == b'-' {
                    return false;
                }
            }
            b'.' => {
                if !previous.is_ascii_alphanumeric() {
                    return false;
                }
            }
            b'-' => {
                if previous == b'.' || previous == b'_' {
                    return false;
                }
            }
            _ => return false,
        }
        previous = b;
    }
    true
}

#[cfg(test)]
mod rules_tests {
    use super::*;

    #[test]
    fn the_runtime_user_is_a_user_of_its_own() {
        for fine in ["openseat-runtime", "_podman", "a1-b_c"] {
            assert_eq!(check_runtime_user(fine), Ok(()), "{fine}");
        }
        let long = "a".repeat(33);
        for refused in ["root", HUB_USER, "nobody", "Bad", "1a", "", long.as_str()] {
            assert!(check_runtime_user(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn the_socket_is_in_a_directory_of_its_own_under_run() {
        assert_eq!(check_socket(Path::new(DEFAULT_SOCKET)), Ok(()));
        assert_eq!(check_socket(Path::new("/run/openseat-pod/p.sock")), Ok(()));
        for refused in [
            // Rootful Podman's socket.
            "/run/podman/podman.sock",
            // The Hub's own run directory and the helper's.
            "/run/openseat/podman.sock",
            "/run/openseat-helper/podman.sock",
            "/run/openseat-/podman.sock",
            "/run/openseat-podman/../podman.sock",
            "/run/openseat-podman/./podman.sock",
            "/run/openseat-podman/sub/podman.sock",
            "/var/lib/openseat-podman/podman.sock",
            "relative/podman.sock",
            "/run/openseat-podman/pod man.sock",
            // The kind's run root.
            "/run/openseat-ctr/podman.sock",
        ] {
            assert!(check_socket(Path::new(refused)).is_err(), "{refused}");
        }
    }

    #[test]
    fn the_hub_s_directories_are_apart_from_the_kind_s() {
        let socket = Path::new(DEFAULT_SOCKET);
        let data = Path::new("/var/lib/openseat");
        assert_eq!(check_apart_as_written(&[data], socket), Ok(()));
        for hub in [
            DATA_ROOT,
            "/var/lib/openseat-podman/hub",
            "/var/lib",
            "/run/openseat-podman",
            RUNTIME_HOME,
            "/var/lib/openseat/../openseat-podman",
        ] {
            assert!(
                check_apart_as_written(&[data, Path::new(hub)], socket).is_err(),
                "{hub}"
            );
        }
    }

    #[test]
    fn a_range_avoids_the_system_ids_and_nobody() {
        assert_eq!(check_uid_range(1000, 65533), Ok(()));
        assert_eq!(check_uid_range(65535, 65535), Ok(()));
        for (first, last) in [
            (999, 2000),
            (0, 10),
            (60000, 65534),
            (65534, 65535),
            (2000, 1000),
        ] {
            assert!(check_uid_range(first, last).is_err(), "[{first}, {last}]");
        }
    }

    #[test]
    fn stored_ids_outside_the_ranges_name_their_spaces() {
        let one = crate::id::SpaceId::new();
        let two = crate::id::SpaceId::new();
        let stored = |uid: u32, releasing: bool, space| StoredUid {
            space,
            uid,
            releasing,
        };
        let fine = [stored(10000, false, one), stored(60000, true, two)];
        assert_eq!(
            check_stored_uids(&fine, (10000, 60000), (9000, 9999)),
            Ok(())
        );
        // The operator narrowed space_uids and moved build_uids onto the
        // first id: both spaces are named, the one being released too.
        let why = check_stored_uids(&fine, (11000, 59999), (10000, 10999)).unwrap_err();
        assert!(why.contains(&one.to_string()), "{why}");
        assert!(
            why.contains(&format!("{two} (60000, being released)")),
            "{why}"
        );
        // Inside build_uids alone is enough.
        let why = check_stored_uids(&fine[..1], (9000, 60000), (10000, 10000)).unwrap_err();
        assert!(why.contains(&one.to_string()), "{why}");
    }

    #[test]
    fn the_probe_id_is_in_neither_range() {
        assert_eq!(probe_id((10_000, 60_000), (9000, 9999)), Some(65_533));
        assert_eq!(probe_id((1000, 65_533), (9000, 9999)), None);
        assert_eq!(probe_id((60_000, 65_533), (1000, 59_999)), None);
        // The peer's id, one below, is a space's: not this pair.
        assert_eq!(probe_id((60_000, 65_532), (1000, 59_999)), None);
        assert_eq!(probe_id((60_000, 65_531), (1000, 59_999)), Some(65_533));
    }

    /// GX-27: a container with an id of another range would be in the group
    /// of a volume. Mutations caught: each of the refusals removed.
    #[test]
    fn the_range_of_groups_meets_no_other() {
        let (spaces, builds) = (DEFAULT_SPACE_UIDS, DEFAULT_BUILD_UIDS);
        let check = |range| check_volume_gids(range, spaces, builds);
        for fine in [
            DEFAULT_VOLUME_GIDS,
            (1000, 8999),
            (60_001, 65_531),
            (65_535, 65_535),
            (61_000, 61_000),
        ] {
            assert_eq!(check(fine), Ok(()), "{fine:?}");
        }
        for (range, why) in [
            ((999, 1500), "within 1000 to 65535"),
            ((65_535, 65_536), "within 1000 to 65535"),
            ((62_000, 61_000), "the first not greater"),
            ((65_534, 65_534), "holds 65534"),
            ((60_001, 65_535), "holds 65534"),
            // The first id, the last, the whole, a part.
            ((60_000, 60_001), "meets space_uids [10000, 60000]"),
            ((9_999, 10_000), "meets space_uids [10000, 60000]"),
            ((20_000, 20_001), "meets space_uids [10000, 60000]"),
            ((8_000, 9_000), "meets build_uids [9000, 9999]"),
            ((9_500, 9_600), "meets build_uids [9000, 9999]"),
            // The probes' id and the one below it.
            ((65_533, 65_533), "65532 and 65533"),
            ((61_000, 65_532), "65532 and 65533"),
        ] {
            let refused = check(range).expect_err(&format!("{range:?}"));
            assert!(refused.contains(why), "{range:?}: {refused}");
            assert!(
                refused.contains(&format!("[{}, {}]", range.0, range.1)),
                "{refused}"
            );
        }
        // The probes' ids follow the other two ranges.
        let refused = check_volume_gids((61_000, 61_999), (62_000, 65_533), builds).unwrap_err();
        assert!(refused.contains("61998 and 61999"), "{refused}");
    }

    /// Without `volume_gids` the entry has the default, by the same rules:
    /// where another range has a part of it there are no volumes, and
    /// nothing else changes.
    #[test]
    fn the_default_range_of_groups_meets_no_other() {
        let mut entry = crate::config::PodmanConfig::default();
        assert_eq!(entry.volume_group_ids(), Ok(DEFAULT_VOLUME_GIDS));
        entry.space_uids = (20_000, 61_000);
        let why = entry.volume_group_ids().unwrap_err();
        assert!(
            why.contains("volume_gids") && why.contains("space_uids [20000, 61000]"),
            "{why}"
        );
        entry.volume_gids = Some([62_000, 62_999]);
        assert_eq!(entry.volume_group_ids(), Ok((62_000, 62_999)));
        entry.space_uids = (62_500, 62_600);
        assert!(entry.volume_group_ids().is_err());
        let mut entry = crate::config::PodmanConfig {
            build_uids: (61_999, 62_100),
            ..Default::default()
        };
        assert!(entry.volume_group_ids().unwrap_err().contains("build_uids"));
        entry.build_uids = (9000, 9999);
        entry.space_uids = (62_000, 65_533);
        assert!(entry.volume_group_ids().unwrap_err().contains("61999"));
    }

    /// DL-19: the data directory is the Hub's user's alone. Mutations
    /// caught: each comparison left out.
    #[test]
    fn volumes_inside_the_data_directory_are_refused() {
        let mut config = crate::config::HubConfig::default();
        let with = |config: &mut crate::config::HubConfig, dir: &str| {
            config.storage.volumes_dir = Some(dir.into());
        };
        let entry = crate::config::BackendConfig {
            name: "containers".into(),
            kind: crate::config::BackendKind::Podman,
            ..config.backends[0].clone()
        };
        config.backends.push(entry);
        // The default place.
        let why = volumes_root(&config, "containers").unwrap_err();
        for part in [
            "storage.volumes_dir",
            "/var/lib/openseat/volumes",
            PRINT_SETUP,
        ] {
            assert!(why.contains(part), "{part}: {why}");
        }
        with(&mut config, "/data/volumes");
        assert_eq!(
            volumes_root(&config, "containers"),
            Ok(PathBuf::from("/data/volumes/podman/containers"))
        );
        // Also where the data directory is written with `..`.
        config.server.data_dir = "/data/x/../volumes".into();
        assert!(volumes_root(&config, "containers").is_err());
        config.server.data_dir = "/data/volumes/podman".into();
        assert!(volumes_root(&config, "containers").is_err());
        config.server.data_dir = "/data/volumes/podman/containers/hub".into();
        assert!(volumes_root(&config, "containers").is_err());
        config.server.data_dir = "/var/lib/openseat".into();
        for (dir, why) in [
            ("/var/lib/openseat", "/var/lib/openseat"),
            ("/var/lib/openseat/volumes/more", "/var/lib/openseat"),
            ("/etc/openseat/keys/v", "/etc/openseat/keys"),
            // The undo of the set-up removes the first; the second is in
            // memory; the third is Podman's storage.
            ("/var/lib/openseat-podman/volumes", DATA_ROOT),
            ("/run/openseat-ctr/volumes", RUN_ROOT),
            ("/var/lib/openseat-runtime/volumes", RUNTIME_HOME),
            ("/run/openseat-podman/volumes", SOCKET_DIR),
            // What a script and a mount cannot hold safely.
            ("volumes", "plain absolute path"),
            ("/data/../var/lib/openseat/volumes", "plain absolute path"),
            ("/data/my volumes", "plain absolute path"),
            ("/data/$(id)", "plain absolute path"),
        ] {
            with(&mut config, dir);
            let refused = volumes_root(&config, "containers").expect_err(dir);
            assert!(
                refused.contains(why) && refused.contains("storage.volumes_dir"),
                "{dir}: {refused}"
            );
        }
        with(&mut config, "/data/volumes");
        for name in ["default", "none"] {
            let refused = volumes_root(&config, name).unwrap_err();
            assert!(refused.contains(&format!("`{name}`")), "{refused}");
        }
        // The set-up reads the file before a name in it is checked.
        for name in ["..", ".", "a/b", "", "/etc", "a b"] {
            config.backends[1].name = name.into();
            assert!(volumes_root(&config, name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn an_image_reference_has_the_documented_forms_and_no_credentials() {
        let hex = "0123456789abcdef".repeat(4);
        for fine in [
            "localhost/openseat/python:2026-11".to_owned(),
            "localhost/openseat-base:1".to_owned(),
            "registry.example:5000/team/r_base:4.4.1".to_owned(),
            "docker.io/library/python:3.12-slim".to_owned(),
            "python:3.12".to_owned(),
            format!("registry.example/team/python@sha256:{hex}"),
            hex.clone(),
            format!("sha256:{hex}"),
        ] {
            assert_eq!(check_image_reference(&fine), Ok(()), "{fine}");
        }
        for refused in [
            // No tag, no digest.
            "localhost/openseat/python".to_owned(),
            "python".to_owned(),
            // Credentials, a URL, a short id.
            "user:secret@registry.example/team/python:1".to_owned(),
            "https://registry.example/team/python:1".to_owned(),
            "0123456789ab".to_owned(),
            // Upper case in a path, an empty tag, a bad digest.
            "localhost/Team/python:1".to_owned(),
            "localhost/team/python:".to_owned(),
            format!("localhost/team/python@sha512:{hex}"),
            "-python:1".to_owned(),
            "python:1 2".to_owned(),
            format!("python:{}", "t".repeat(129)),
        ] {
            assert!(check_image_reference(&refused).is_err(), "{refused}");
        }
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

    /// The file is of version 1 of the set-up still, and so are the
    /// containers that a host has: another value would make each of them
    /// another than its plan (`openseat_exec::podman::drift`), and stop
    /// Podman's API service when the set-up runs again.
    #[test]
    fn a_new_set_up_changes_no_canary() {
        assert_eq!(SETUP_VERSION, 2);
        assert_eq!(CONF_CANARY_VALUE, "1");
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
