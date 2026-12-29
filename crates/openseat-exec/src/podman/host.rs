//! What the kind reads of its host, read-only: the user and group
//! databases, the host's addresses, the mount table, the files of the
//! set-up and the seccomp filter (C71, C100, C106, C115). Each check takes
//! what it reads as text or as facts, so that tests give their own; the
//! readers beside them read the host's. Nothing here changes the host.
//!
//! `openseat-hub containers` prints its scripts with the same functions
//! (moved here from the Hub's `containers` module in 4.3-F).

use openseat_types::podman::{SOCKET_DIR_PREFIX, apart_refusal, kind_dirs, volumes_inside};
use serde_json::Value;
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------
// Users and groups

/// The user id of `user` in the text of `/etc/passwd`.
/// Digits only: `u32::from_str` would also take a leading `+`.
pub fn uid_in_passwd(passwd: &str, user: &str) -> Option<u32> {
    passwd_field(passwd, user, 2)
}

/// The primary group id of `user` in the text of `/etc/passwd`.
pub fn gid_in_passwd(passwd: &str, user: &str) -> Option<u32> {
    passwd_field(passwd, user, 3)
}

fn passwd_field(passwd: &str, user: &str, n: usize) -> Option<u32> {
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        (fields.next() == Some(user))
            .then(|| {
                fields
                    .nth(n - 1)
                    .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|id| id.parse().ok())
            })
            .flatten()
    })
}

/// The id of `group` in the text of `/etc/group`.
pub fn gid_in_group(group: &str, name: &str) -> Option<u32> {
    group.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        (fields.first() == Some(&name) && fields.len() >= 3)
            .then(|| {
                let gid = fields[2];
                (!gid.is_empty() && gid.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| gid.parse().ok())
                    .flatten()
            })
            .flatten()
    })
}

/// What [`check_runtime_groups`] found: refusals, then warnings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub refusals: Vec<String>,
    pub warnings: Vec<String>,
}

/// The runtime user's groups (C115(5), section 12 of the start checks):
/// it is in the Hub's group neither as its primary group nor as a member;
/// it is a member of no other group (no supplementary groups); no other
/// user has its primary group, and the group has no members. The Hub's
/// group having members other than the Hub's user is a warning: each can
/// connect to the runtime's socket.
pub fn check_runtime_groups(
    passwd: &str,
    group: &str,
    runtime_user: &str,
    hub_group: &str,
) -> Found {
    let mut found = Found::default();
    let Some(primary) = gid_in_passwd(passwd, runtime_user) else {
        found
            .refusals
            .push(format!("there is no user {runtime_user} in /etc/passwd"));
        return found;
    };
    let hub_gid = gid_in_group(group, hub_group);
    if hub_gid == Some(primary) {
        found.refusals.push(format!(
            "{runtime_user}'s primary group is {hub_group}, the Hub's group: it could read what \
             the Hub's group may read"
        ));
    }
    for line in group.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        let [name, _, gid, members, ..] = fields.as_slice() else {
            continue;
        };
        let members: Vec<&str> = members.split(',').filter(|m| !m.is_empty()).collect();
        if members.contains(&runtime_user) {
            found.refusals.push(format!(
                "{runtime_user} is a member of the group {name}: it must have no supplementary \
                 groups (`gpasswd -d {runtime_user} {name}`)"
            ));
        }
        if gid.parse::<u32>().ok() == Some(primary) && !members.is_empty() {
            found.refusals.push(format!(
                "{runtime_user}'s group {name} has members ({}): it must be alone in its group",
                members.join(", ")
            ));
        }
        if *name == hub_group {
            let others: Vec<&str> = members
                .iter()
                .copied()
                .filter(|m| *m != openseat_types::podman::HUB_USER && *m != runtime_user)
                .collect();
            if !others.is_empty() {
                found.warnings.push(format!(
                    "the Hub's group {hub_group} has other members ({}): each can connect to \
                     the runtime's socket and so act as the runtime user",
                    others.join(", ")
                ));
            }
        }
    }
    for line in passwd.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() > 3
            && fields[0] != runtime_user
            && fields[3].parse::<u32>().ok() == Some(primary)
        {
            found.refusals.push(format!(
                "the user {} has {runtime_user}'s primary group: {runtime_user} must be alone in \
                 its group",
                fields[0]
            ));
        }
    }
    found
}

/// Whether the runtime user may run `cron` or `at` jobs, which run
/// outside its manager and slice, without the address rules (C115(5)):
/// a warning for each tool whose allow file names it, or that has no
/// allow file and a deny file that does not name it. `etc` is `/etc`.
/// Where neither file exists the set-up decided (it says so when it
/// cannot tell), and nothing is said here.
pub fn job_warnings(etc: &Path, runtime_user: &str) -> Vec<String> {
    let names = |path: &Path| -> Option<bool> {
        let text = std::fs::read_to_string(path).ok()?;
        Some(text.lines().any(|line| line.trim() == runtime_user))
    };
    let mut out = Vec::new();
    for tool in ["cron", "at"] {
        let allow = etc.join(format!("{tool}.allow"));
        let deny = etc.join(format!("{tool}.deny"));
        let may = match (names(&allow), names(&deny)) {
            (Some(true), _) => true,
            (Some(false), _) => false,
            (None, Some(denied)) => !denied,
            (None, None) => false,
        };
        if may {
            out.push(format!(
                "{runtime_user} may use {tool} ({} or {}): its jobs run without the address \
                 rules; print the set-up again and run it",
                allow.display(),
                deny.display()
            ));
        }
    }
    out
}

// ---------------------------------------------------------------------
// Addresses

/// The addresses that get a rule of their own: none of loopback, none
/// unspecified, none that the link-local ranges already deny.
pub fn host_rule_addresses(addresses: &[IpAddr]) -> Vec<IpAddr> {
    let mut kept: Vec<IpAddr> = addresses
        .iter()
        .copied()
        .filter(|a| match a {
            IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_unspecified() && !v4.is_link_local(),
            IpAddr::V6(v6) => {
                !v6.is_loopback() && !v6.is_unspecified() && (v6.segments()[0] & 0xffc0) != 0xfe80
            }
        })
        .collect();
    kept.sort();
    kept.dedup();
    kept
}

/// The IPv4 addresses of this host, from the text of `/proc/net/fib_trie`:
/// each `/32 host LOCAL` entry.
pub fn parse_fib_trie(text: &str) -> BTreeSet<Ipv4Addr> {
    let mut last = None;
    let mut found = BTreeSet::new();
    for line in text.lines() {
        let line = line.trim_start();
        if let Some(rest) = line.strip_prefix("|-- ") {
            last = rest.trim().parse().ok();
        } else if line.starts_with("+-- ") {
            last = None;
        } else if line.starts_with("/32 host LOCAL")
            && let Some(address) = last
        {
            found.insert(address);
        }
    }
    found
}

/// The IPv6 addresses of this host, from the text of `/proc/net/if_inet6`.
pub fn parse_if_inet6(text: &str) -> BTreeSet<Ipv6Addr> {
    text.lines()
        .filter_map(|line| {
            let hex = line.split_whitespace().next()?;
            (hex.len() == 32)
                .then(|| u128::from_str_radix(hex, 16).ok())
                .flatten()
                .map(Ipv6Addr::from)
        })
        .collect()
}

/// Whether this host has no IPv6 at all: `if_inet6` (`/proc/net/if_inet6`)
/// is not in a directory that is there. A kernel with IPv6 has the file,
/// also when it is switched off on every interface. Anything else that goes
/// wrong with the look is no answer, so not a yes.
pub fn without_ipv6(if_inet6: &Path) -> bool {
    let missing =
        std::fs::metadata(if_inet6).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    missing && if_inet6.parent().is_some_and(Path::is_dir)
}

/// Every address of this host's network namespace, IPv4 then IPv6.
pub fn host_addresses() -> Result<Vec<IpAddr>, String> {
    let v4 = std::fs::read_to_string("/proc/net/fib_trie");
    let v6 = std::fs::read_to_string("/proc/net/if_inet6");
    addresses_from(v4, v6)
}

/// The host's addresses from the two files as read. Anything but a
/// missing `if_inet6` (IPv6 off) is a refusal, and so is a `fib_trie`
/// without 127.0.0.1: a format the parser does not know, or another
/// network namespace, would otherwise give rules that deny nothing.
pub fn addresses_from(
    v4: std::io::Result<String>,
    v6: std::io::Result<String>,
) -> Result<Vec<IpAddr>, String> {
    let v4 =
        v4.map_err(|e| format!("cannot read the host's addresses from /proc/net/fib_trie: {e}"))?;
    let v6 = match v6 {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(format!(
                "cannot read the host's IPv6 addresses from /proc/net/if_inet6: {e}"
            ));
        }
    };
    let v4 = parse_fib_trie(&v4);
    if !v4.contains(&Ipv4Addr::LOCALHOST) {
        return Err(
            "/proc/net/fib_trie does not list 127.0.0.1: its format is not one this Hub \
             reads, or this is not the host's network namespace; print the script on the \
             host itself"
                .to_owned(),
        );
    }
    let mut all: Vec<IpAddr> = v4.into_iter().map(IpAddr::V4).collect();
    all.extend(parse_if_inet6(&v6).into_iter().map(IpAddr::V6));
    Ok(all)
}

/// The gateways of the host's default routes, from `/proc/net/route`
/// (the gateway field is the address in the kernel's byte order, written
/// as hexadecimal). A probe with an allowed network tries a listener of
/// the Hub's through each (C120(5)).
pub fn default_gateways(route: &str) -> Vec<Ipv4Addr> {
    route
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let (destination, gateway) = (fields.get(1)?, fields.get(2)?);
            if *destination != "00000000" {
                return None;
            }
            let raw = u32::from_str_radix(gateway, 16).ok()?;
            (raw != 0).then(|| Ipv4Addr::from(raw.to_le_bytes()))
        })
        .collect()
}

// ---------------------------------------------------------------------
// Paths apart (C89)

/// A path as the kernel resolves it: `..` refused, links followed as far
/// as the path exists, the rest added as written.
pub fn resolved(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "{} is not an absolute path without `..`",
            path.display()
        ));
    }
    let mut existing = path;
    let mut rest = Vec::new();
    loop {
        if let Ok(real) = existing.canonicalize() {
            return Ok(rest.iter().rev().fold(real, |p, name| p.join(name)));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                existing = parent;
            }
            _ => return Ok(path.to_path_buf()),
        }
    }
}

/// No path of `hub` is inside a path of `kind` or holds one, as written
/// and as resolved.
pub fn paths_apart(hub: &[&Path], kind: &[&Path]) -> Result<(), String> {
    for h in hub {
        for k in kind {
            let (rh, rk) = (resolved(h)?, resolved(k)?);
            if h.starts_with(k) || k.starts_with(h) || rh.starts_with(&rk) || rk.starts_with(&rh) {
                return Err(apart_refusal(h, k));
            }
        }
    }
    Ok(())
}

/// The directory `root` of an entry's volumes, in `volumes_dir`, is apart
/// from the Hub's directories `hub` and from the kind's own, also as the
/// host resolves the paths (DL-19; `volumes_root` compares them as they
/// are written). The printed set-up and the kind both ask here.
pub fn volumes_apart(
    root: &Path,
    volumes_dir: &Path,
    hub: [&Path; 2],
    socket: &Path,
) -> Result<(), String> {
    for other in hub.into_iter().chain(kind_dirs(socket)) {
        if paths_apart(&[root], &[other]).is_err() {
            return Err(volumes_inside(volumes_dir, other));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Mounts

/// The mount points of `/proc/self/mountinfo` (its bytes), each with its
/// file system type and its super block options, in order. Octal escapes
/// (`\040`) are decoded.
pub fn mounts(mountinfo: &[u8]) -> Vec<(PathBuf, String, String)> {
    use std::os::unix::ffi::OsStringExt;
    let mut out = Vec::new();
    for line in mountinfo.split(|b| *b == b'\n') {
        let fields: Vec<&[u8]> = line.split(|b| *b == b' ').collect();
        let Some(dash) = fields.iter().position(|f| *f == b"-") else {
            continue;
        };
        if fields.len() < 5 || fields.len() < dash + 4 {
            continue;
        }
        let point = unescape(fields[4]);
        let fs = String::from_utf8_lossy(fields[dash + 1]).into_owned();
        let options = String::from_utf8_lossy(fields[dash + 3]).into_owned();
        out.push((
            PathBuf::from(std::ffi::OsString::from_vec(point)),
            fs,
            options,
        ));
    }
    out
}

fn unescape(field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    let mut i = 0;
    while i < field.len() {
        if field[i] == b'\\'
            && i + 3 < field.len()
            && field[i + 1..i + 4]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let value = field[i + 1..i + 4]
                .iter()
                .fold(0u32, |v, b| v * 8 + u32::from(b - b'0'));
            out.push(u8::try_from(value).unwrap_or(b'?'));
            i += 4;
        } else {
            out.push(field[i]);
            i += 1;
        }
    }
    out
}

/// The mount points strictly below `root`: anything mounted there could
/// put another file system under a runtime directory (section 12).
pub fn mounted_below(mountinfo: &[u8], root: &Path) -> Vec<PathBuf> {
    mounts(mountinfo)
        .into_iter()
        .map(|(point, _, _)| point)
        .filter(|point| point != root && point.starts_with(root))
        .collect()
}

/// Whether the last mount of `/proc` hides other users' processes
/// (`hidepid=1`, `2`, `invisible` or `noaccess`): then the Hub cannot read
/// conmon's entry, and only Podman's answers decide whether an instance is
/// gone (C97). A warning.
pub fn proc_hides_pids(mountinfo: &[u8]) -> bool {
    mounts(mountinfo)
        .into_iter()
        .rev()
        .find(|(point, fs, _)| point == Path::new("/proc") && fs == "proc")
        .is_some_and(|(_, _, options)| {
            options.split(',').any(|o| {
                matches!(
                    o,
                    "hidepid=1" | "hidepid=2" | "hidepid=invisible" | "hidepid=noaccess"
                )
            })
        })
}

// ---------------------------------------------------------------------
// Files of the set-up and the package

/// What a check of a file or directory sees: its type, owner, group and
/// mode, and whether it has an access-control list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Facts {
    pub is_dir: bool,
    pub is_file: bool,
    pub is_link: bool,
    pub uid: u32,
    pub gid: u32,
    /// The permission bits with set-user-id, set-group-id and sticky.
    pub mode: u32,
    pub acl: bool,
}

/// Reads a path's [`Facts`] without following a link in its last
/// component.
pub fn facts(path: &Path) -> std::io::Result<Facts> {
    let meta = std::fs::symlink_metadata(path)?;
    Ok(Facts {
        is_dir: meta.is_dir(),
        is_file: meta.is_file(),
        is_link: meta.file_type().is_symlink(),
        uid: meta.uid(),
        gid: meta.gid(),
        mode: meta.mode() & 0o7777,
        acl: !meta.file_type().is_symlink() && has_acl(path),
    })
}

/// Whether the path has an access-control list beyond its mode: the
/// attribute `system.posix_acl_access` (or a default list on a
/// directory). Read without following a link.
pub fn has_acl(path: &Path) -> bool {
    ["system.posix_acl_access", "system.posix_acl_default"]
        .iter()
        .any(|name| {
            let mut buf = [0u8; 4096];
            rustix::fs::lgetxattr(path, *name, &mut buf).is_ok_and(|n| n > 4)
        })
}

/// A file of the set-up or the package that only root may change: a
/// regular file, root's, of exactly `mode`, without an access-control
/// list, in a directory that is root's and that nobody else may write
/// (C71, section 12). `parent` the directory's facts.
pub fn check_root_file(path: &Path, file: &Facts, parent: &Facts, mode: u32) -> Result<(), String> {
    let shown = path.display();
    if !file.is_file || file.is_link {
        return Err(format!("{shown} is not a regular file"));
    }
    if file.uid != 0 || file.gid != 0 {
        return Err(format!(
            "{shown} belongs to {}:{}, not to root:root",
            file.uid, file.gid
        ));
    }
    if file.mode != mode {
        return Err(format!(
            "{shown} has the mode {:04o}, not {mode:04o}",
            file.mode
        ));
    }
    if file.acl {
        return Err(format!("{shown} has an access-control list"));
    }
    let dir = path.parent().unwrap_or(Path::new("/")).display();
    if parent.uid != 0 || parent.mode & 0o022 != 0 || parent.acl {
        return Err(format!(
            "{dir}, which holds {shown}, is not root's alone (owner {}, mode {:04o}{})",
            parent.uid,
            parent.mode,
            if parent.acl {
                ", with an access-control list"
            } else {
                ""
            }
        ));
    }
    Ok(())
}

/// Reads and checks a root-only file ([`check_root_file`]).
pub fn read_root_file(path: &Path, mode: u32) -> Result<String, String> {
    let file = facts(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let parent_path = path.parent().unwrap_or(Path::new("/"));
    let parent =
        facts(parent_path).map_err(|e| format!("cannot read {}: {e}", parent_path.display()))?;
    check_root_file(path, &file, &parent, mode)?;
    std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))
}

/// The set-up's version from the text of its record
/// ([`openseat_types::podman::SETUP_FILE`]): its first line, digits only.
pub fn setup_version(text: &str) -> Result<u32, String> {
    let first = text.lines().next().unwrap_or_default().trim();
    if first.is_empty() || !first.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "the set-up's record holds `{}`, not a version number",
            first.escape_debug()
        ));
    }
    first
        .parse()
        .map_err(|_| format!("the set-up's version `{first}` is too large"))
}

/// The contents of `containers.conf` the set-up writes are checked by
/// their effect (the probe container's canary annotation); the mounts file
/// must be empty: Podman would add its entries to every container.
pub fn check_mounts_file(text: &str) -> Result<(), String> {
    if text
        .lines()
        .any(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
    {
        Err(format!(
            "{} names mounts: Podman would add them to every container; it must be empty",
            openseat_types::podman::MOUNTS_FILE
        ))
    } else {
        Ok(())
    }
}

/// What the kind's seccomp filter must mean (the check of
/// `scripts/verify-release.sh`, SECCOMP_MEANING, in Rust): it refuses
/// what it does not allow; it names x86_64 and aarch64 alone; no rule is
/// written with the singular `name` (which the rest of the check would
/// not see, F3); `unshare` is refused with `EPERM`, `clone3` with
/// `ENOSYS`, and `clone` allowed only without `CLONE_NEWUSER`.
pub fn check_seccomp(text: &str) -> Result<(), String> {
    let filter: Value =
        serde_json::from_str(text).map_err(|e| format!("the seccomp filter is not JSON: {e}"))?;
    let wrong = |what: &str| Err(format!("the seccomp filter {what}"));
    if filter["defaultAction"] != "SCMP_ACT_ERRNO" {
        return wrong("does not refuse what it does not allow (`defaultAction`)");
    }
    let Some(rules) = filter["syscalls"].as_array() else {
        return wrong("has no list of rules (`syscalls`)");
    };
    if rules.iter().any(|r| r.get("name").is_some()) {
        return wrong("has a rule written with the singular `name`");
    }
    let mut arches: Vec<&str> = filter["archMap"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|e| e["architecture"].as_str())
                .collect()
        })
        .unwrap_or_default();
    arches.sort_unstable();
    if arches != ["SCMP_ARCH_AARCH64", "SCMP_ARCH_X86_64"] {
        return wrong("does not name x86_64 and aarch64 alone (`archMap`)");
    }
    let naming = |call: &str| -> Vec<&Value> {
        rules
            .iter()
            .filter(|r| {
                r["names"]
                    .as_array()
                    .is_some_and(|n| n.iter().any(|x| x == call))
            })
            .collect()
    };
    let expect = [
        (
            "unshare",
            serde_json::json!({"names": ["unshare"], "action": "SCMP_ACT_ERRNO", "errnoRet": 1}),
        ),
        (
            "clone3",
            serde_json::json!({"names": ["clone3"], "action": "SCMP_ACT_ERRNO", "errnoRet": 38}),
        ),
        (
            "clone",
            serde_json::json!({"names": ["clone"], "action": "SCMP_ACT_ALLOW",
                "args": [{"index": 0, "value": 268_435_456, "valueTwo": 0,
                          "op": "SCMP_CMP_MASKED_EQ"}]}),
        ),
    ];
    for (call, rule) in expect {
        if naming(call) != [&rule] {
            return Err(format!(
                "the seccomp filter's rules for `{call}` are not the one rule {rule}: a user \
                 namespace could be made"
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// The socket's directory (C70, C71)

/// The socket's directory as the kind needs it: under `/run`, named
/// `openseat-…`, a directory (not a link) of the runtime user and the
/// Hub's group with no bits for others and no access-control list.
pub fn check_socket_dir(
    dir: &Path,
    facts: &Facts,
    runtime_uid: u32,
    hub_gid: u32,
) -> Result<(), String> {
    let shown = dir.display();
    let named = dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(SOCKET_DIR_PREFIX));
    if !named {
        return Err(format!(
            "the socket's directory {shown} is not named {SOCKET_DIR_PREFIX}…"
        ));
    }
    if facts.is_link || !facts.is_dir {
        return Err(format!("the socket's directory {shown} is not a directory"));
    }
    if facts.uid != runtime_uid || facts.gid != hub_gid {
        return Err(format!(
            "the socket's directory {shown} belongs to {}:{}, not to the runtime user ({runtime_uid}) \
             and the Hub's group ({hub_gid})",
            facts.uid, facts.gid
        ));
    }
    if facts.mode & 0o007 != 0 {
        return Err(format!(
            "the socket's directory {shown} is open to others (mode {:04o})",
            facts.mode
        ));
    }
    if facts.acl {
        return Err(format!(
            "the socket's directory {shown} has an access-control list"
        ));
    }
    Ok(())
}

/// Every directory above the socket's (`/run` and `/`): root's and not
/// writable by others.
pub fn check_socket_parents(dir: &Path) -> Result<(), String> {
    if dir.parent() != Some(Path::new("/run")) {
        return Err(format!(
            "the socket's directory {} is not directly under /run",
            dir.display()
        ));
    }
    for above in [Path::new("/run"), Path::new("/")] {
        let f = facts(above).map_err(|e| format!("cannot read {}: {e}", above.display()))?;
        if f.uid != 0 || f.mode & 0o022 != 0 {
            return Err(format!(
                "{} is not root's alone (owner {}, mode {:04o})",
                above.display(),
                f.uid,
                f.mode
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a file that is not there says that the host has no IPv6: not an
    /// empty one (IPv6 switched off), and not a `/proc` that is not there.
    #[test]
    fn a_host_is_without_ipv6_only_when_the_kernel_lists_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("if_inet6");
        assert!(without_ipv6(&file));
        assert!(!without_ipv6(&dir.path().join("none/if_inet6")));
        std::fs::write(&file, "").unwrap();
        assert!(!without_ipv6(&file));
        assert!(!without_ipv6(&file.join("below")), "not a directory");
    }

    #[test]
    fn the_default_routes_gateway_is_read_in_the_kernels_order() {
        let route = "Iface\tDestination\tGateway \tFlags\n\
                     eth0\t00000000\t0102000A\t0003\n\
                     eth0\t0002000A\t00000000\t0001\n";
        assert_eq!(default_gateways(route), vec![Ipv4Addr::new(10, 0, 2, 1)]);
        assert!(default_gateways("Iface\n").is_empty());
    }

    const PASSWD: &str = "root:x:0:0::/root:/bin/sh\nopenseat:x:990:990::/var/lib/openseat:/usr/sbin/nologin\nopenseat-runtime:x:991:991::/var/lib/openseat-runtime:/bin/sh\n";
    const GROUP: &str = "root:x:0:\nopenseat:x:990:\nopenseat-runtime:x:991:\n";

    #[test]
    fn a_runtime_user_alone_in_its_group_passes() {
        let found = check_runtime_groups(PASSWD, GROUP, "openseat-runtime", "openseat");
        assert_eq!(found, Found::default());
    }

    #[test]
    fn the_runtime_users_groups_are_refused_each_by_name() {
        let group = "root:x:0:\nopenseat:x:990:openseat-runtime,alice\nopenseat-runtime:x:991:bob\nsudo:x:27:openseat-runtime\n";
        let passwd = format!("{PASSWD}carol:x:1001:991::/home/carol:/bin/sh\n");
        let found = check_runtime_groups(&passwd, group, "openseat-runtime", "openseat");
        let all = found.refusals.join("\n");
        assert!(all.contains("member of the group openseat"), "{all}");
        assert!(all.contains("member of the group sudo"), "{all}");
        assert!(all.contains("has members (bob)"), "{all}");
        assert!(
            all.contains("carol has openseat-runtime's primary group"),
            "{all}"
        );
        assert_eq!(found.warnings.len(), 1, "{:?}", found.warnings);
        assert!(found.warnings[0].contains("alice"));
        let primary = "openseat-runtime:x:991:990::/:/bin/sh\nopenseat:x:990:990::/:/bin/sh\n";
        let found = check_runtime_groups(primary, GROUP, "openseat-runtime", "openseat");
        assert!(found.refusals[0].contains("primary group is openseat"));
        let found = check_runtime_groups(PASSWD, GROUP, "nobody-here", "openseat");
        assert!(found.refusals[0].contains("no user nobody-here"));
    }

    #[test]
    fn cron_and_at_are_warned_of_only_where_the_user_may_use_them() {
        let etc = tempfile::tempdir().unwrap();
        assert!(job_warnings(etc.path(), "r").is_empty());
        std::fs::write(etc.path().join("cron.deny"), "someone\n").unwrap();
        std::fs::write(etc.path().join("at.allow"), "r\n").unwrap();
        let w = job_warnings(etc.path(), "r");
        assert_eq!(w.len(), 2, "{w:?}");
        std::fs::write(etc.path().join("cron.deny"), "r\n").unwrap();
        std::fs::write(etc.path().join("at.allow"), "root\n").unwrap();
        assert!(job_warnings(etc.path(), "r").is_empty());
    }

    #[test]
    fn mounts_below_the_runtime_root_and_hidepid_are_seen() {
        let info = b"22 1 0:21 / /proc rw,nosuid - proc proc rw,hidepid=invisible\n\
            30 1 0:40 / /run/openseat-ctr rw - tmpfs tmpfs rw,size=1k\n\
            31 30 0:41 / /run/openseat-ctr/i/x\\040y rw - tmpfs tmpfs rw\n";
        assert_eq!(
            mounted_below(info, Path::new("/run/openseat-ctr")),
            vec![PathBuf::from("/run/openseat-ctr/i/x y")]
        );
        assert!(proc_hides_pids(info));
        let plain = b"22 1 0:21 / /proc rw,nosuid - proc proc rw\n";
        assert!(!proc_hides_pids(plain));
        assert!(mounted_below(plain, Path::new("/run/openseat-ctr")).is_empty());
    }

    fn root(mode: u32, is_dir: bool) -> Facts {
        Facts {
            is_dir,
            is_file: !is_dir,
            is_link: false,
            uid: 0,
            gid: 0,
            mode,
            acl: false,
        }
    }

    #[test]
    fn a_root_file_is_refused_for_each_wrong_fact() {
        let p = Path::new("/etc/openseat/podman-setup");
        let dir = root(0o755, true);
        assert!(check_root_file(p, &root(0o644, false), &dir, 0o644).is_ok());
        assert!(check_root_file(p, &root(0o664, false), &dir, 0o644).is_err());
        let mut other = root(0o644, false);
        other.uid = 5;
        assert!(check_root_file(p, &other, &dir, 0o644).is_err());
        let mut acl = root(0o644, false);
        acl.acl = true;
        assert!(check_root_file(p, &acl, &dir, 0o644).is_err());
        assert!(check_root_file(p, &root(0o644, false), &root(0o775, true), 0o644).is_err());
        assert!(check_root_file(p, &root(0o644, true), &dir, 0o644).is_err());
    }

    #[test]
    fn the_setup_version_and_the_mounts_file_are_read() {
        assert_eq!(setup_version("1\n"), Ok(1));
        assert!(setup_version("+1\n").is_err());
        assert!(setup_version("").is_err());
        assert!(check_mounts_file("# nothing\n\n").is_ok());
        assert!(check_mounts_file("/etc/x:/etc/x\n").is_err());
    }

    #[test]
    fn the_packaged_seccomp_filter_means_what_it_must() {
        let text = include_str!("../../../../packaging/seccomp.json");
        assert_eq!(check_seccomp(text), Ok(()));
        let mut filter: Value = serde_json::from_str(text).unwrap();
        let rules = filter["syscalls"].as_array_mut().unwrap();
        let at = rules
            .iter()
            .position(|r| r["names"] == serde_json::json!(["unshare"]))
            .unwrap();
        rules[at]["action"] = "SCMP_ACT_ALLOW".into();
        assert!(
            check_seccomp(&filter.to_string())
                .unwrap_err()
                .contains("unshare")
        );
        let mut filter: Value = serde_json::from_str(text).unwrap();
        filter["syscalls"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"name": "unshare", "action": "SCMP_ACT_ALLOW"}));
        assert!(
            check_seccomp(&filter.to_string())
                .unwrap_err()
                .contains("singular")
        );
        let mut filter: Value = serde_json::from_str(text).unwrap();
        filter["defaultAction"] = "SCMP_ACT_ALLOW".into();
        assert!(check_seccomp(&filter.to_string()).is_err());
        let mut filter: Value = serde_json::from_str(text).unwrap();
        filter["archMap"].as_array_mut().unwrap().pop();
        assert!(check_seccomp(&filter.to_string()).is_err());
    }

    #[test]
    fn the_socket_directory_is_refused_when_open_to_others() {
        let dir = Path::new("/run/openseat-podman");
        let mut f = root(0o750, true);
        f.uid = 991;
        f.gid = 990;
        assert!(check_socket_dir(dir, &f, 991, 990).is_ok());
        f.mode = 0o751;
        assert!(
            check_socket_dir(dir, &f, 991, 990)
                .unwrap_err()
                .contains("open to others")
        );
        f.mode = 0o750;
        assert!(check_socket_dir(dir, &f, 992, 990).is_err());
        assert!(check_socket_dir(Path::new("/run/podman"), &f, 991, 990).is_err());
        f.acl = true;
        assert!(check_socket_dir(dir, &f, 991, 990).is_err());
    }
}
