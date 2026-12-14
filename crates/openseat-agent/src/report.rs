//! The first-contact report (§4 "Messages", `report`; C28, C29, C49, C55,
//! C62): what the agent runs as and what it mounts, read from `/proc` and
//! `stat`, for the Hub to compare with what it planned.

use crate::listeners::Listener;
use serde_json::{Value, json};
use std::os::unix::fs::MetadataExt;

/// One line of `/proc/self/mountinfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountEntry {
    pub path: String,
    pub fstype: String,
    pub source: String,
    /// The mount's own options (`rw,relatime`).
    pub options: String,
    /// The file system's options, after the source.
    pub super_options: String,
}

/// Undoes the octal escapes of `mountinfo` (`\040` is a space).
fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && i + 3 < b.len()
            && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c))
        {
            let v = (b[i + 1] - b'0') as u32 * 64
                + (b[i + 2] - b'0') as u32 * 8
                + (b[i + 3] - b'0') as u32;
            out.push(v as u8);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Reads `mountinfo`'s text. A line that does not parse is skipped.
pub fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    let mut out = Vec::new();
    for line in text.lines() {
        let cols: Vec<&str> = line.split(' ').collect();
        let Some(dash) = cols.iter().position(|c| *c == "-") else {
            continue;
        };
        if cols.len() < 6 || cols.len() < dash + 4 || dash < 6 {
            continue;
        }
        out.push(MountEntry {
            path: unescape(cols[4]),
            options: cols[5].to_owned(),
            fstype: cols[dash + 1].to_owned(),
            source: unescape(cols[dash + 2]),
            super_options: cols[dash + 3].to_owned(),
        });
    }
    out
}

fn status_field(status: &str, name: &str) -> Option<String> {
    status.lines().find_map(|l| {
        l.strip_prefix(name)?
            .strip_prefix(':')
            .map(|v| v.trim().to_owned())
    })
}

/// The AppArmor label and mode from `/proc/self/attr/current` (`label
/// (enforce)`). Where AppArmor is not enabled the file is missing or says
/// `unconfined`.
pub fn parse_apparmor(text: &str) -> (String, String) {
    let t = text.trim_end_matches(['\n', '\0']).trim();
    if t.is_empty() {
        return ("unconfined".into(), String::new());
    }
    if let Some(open) = t.rfind(" (")
        && t.ends_with(')')
    {
        return (t[..open].to_owned(), t[open + 2..t.len() - 1].to_owned());
    }
    (t.to_owned(), String::new())
}

/// The most mounts the report lists; the rest are counted.
pub const MAX_MOUNTS: usize = 256;
/// The most listening sockets the report lists; the rest are counted.
pub const MAX_REPORT_LISTENERS: usize = 64;

fn mount_json(m: &MountEntry) -> Value {
    let (uid, gid, mode) = match std::fs::symlink_metadata(&m.path) {
        Ok(md) => (
            json!(md.uid()),
            json!(md.gid()),
            json!(format!("{:04o}", md.mode() & 0o7777)),
        ),
        Err(_) => (Value::Null, Value::Null, Value::Null),
    };
    json!({
        "path": m.path, "fstype": m.fstype, "source": m.source,
        "options": m.options, "super_options": m.super_options,
        "owner_uid": uid, "owner_gid": gid, "mode": mode,
    })
}

/// Milliseconds since boot, on the clock that counts through suspension.
pub fn boot_time_ms() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    (t.tv_sec as u64) * 1000 + (t.tv_nsec as u64) / 1_000_000
}

/// The facts of the report that come from the process and its mounts.
pub fn process_facts() -> Value {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let (aa, aa_mode) = std::fs::read_to_string("/proc/self/attr/apparmor/current")
        .or_else(|_| std::fs::read_to_string("/proc/self/attr/current"))
        .map(|t| parse_apparmor(&t))
        .unwrap_or_else(|_| ("unconfined".into(), String::new()));
    let mounts =
        parse_mountinfo(&std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default());
    let readonly_root = mounts.iter().rfind(|m| m.path == "/").is_some_and(|m| {
        m.options.split(',').any(|o| o == "ro") || m.super_options.split(',').any(|o| o == "ro")
    });
    let groups: Vec<u32> = rustix::process::getgroups()
        .unwrap_or_default()
        .iter()
        .map(|g| g.as_raw())
        .collect();
    let seccomp = match status_field(&status, "Seccomp").as_deref() {
        Some("0") => "disabled",
        Some("1") => "strict",
        Some("2") => "filter",
        _ => "unknown",
    };
    json!({
        "architecture": std::env::consts::ARCH,
        "uid": rustix::process::getuid().as_raw(),
        "gid": rustix::process::getgid().as_raw(),
        "groups": groups,
        "cap_eff": status_field(&status, "CapEff").unwrap_or_default().to_lowercase(),
        "no_new_privs": status_field(&status, "NoNewPrivs").as_deref() == Some("1"),
        "seccomp": seccomp,
        "apparmor": aa,
        "apparmor_mode": aa_mode,
        "readonly_root": readonly_root,
        "mounts": mounts.iter().take(MAX_MOUNTS).map(mount_json).collect::<Vec<_>>(),
        "mounts_truncated": mounts.len().saturating_sub(MAX_MOUNTS),
        "boot_time_ms": boot_time_ms(),
    })
}

pub fn listeners_json(l: &[Listener]) -> Value {
    Value::Array(
        l.iter()
            .take(MAX_REPORT_LISTENERS)
            .map(|x| json!({"proto": x.proto, "address": x.address, "port": x.port}))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mountinfo_is_read_with_its_escapes() {
        let t = "36 35 98:0 /sub /data\\040dir rw,noatime master:1 - nfs4 srv:/export rw,vers=4.2\n\
                 22 1 0:20 / / ro,relatime shared:1 - overlay overlay ro,lowerdir=/a\n\
                 bad line\n";
        let m = parse_mountinfo(t);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].path, "/data dir");
        assert_eq!(m[0].fstype, "nfs4");
        assert_eq!(m[0].source, "srv:/export");
        assert_eq!(m[0].options, "rw,noatime");
        assert_eq!(m[0].super_options, "rw,vers=4.2");
        assert_eq!(m[1].path, "/");
        assert_eq!(m[1].options, "ro,relatime");
    }

    #[test]
    fn apparmor_label_and_mode() {
        assert_eq!(
            parse_apparmor("openseat-content-1 (enforce)\n"),
            ("openseat-content-1".into(), "enforce".into())
        );
        assert_eq!(
            parse_apparmor("openseat-content-1//&unconfined (enforce)"),
            ("openseat-content-1//&unconfined".into(), "enforce".into())
        );
        assert_eq!(
            parse_apparmor("unconfined\n"),
            ("unconfined".into(), String::new())
        );
        assert_eq!(parse_apparmor(""), ("unconfined".into(), String::new()));
    }

    #[test]
    fn the_process_facts_have_every_field() {
        let f = process_facts();
        for k in [
            "architecture",
            "uid",
            "gid",
            "groups",
            "cap_eff",
            "no_new_privs",
            "seccomp",
            "apparmor",
            "apparmor_mode",
            "readonly_root",
            "mounts",
            "boot_time_ms",
        ] {
            assert!(f.get(k).is_some(), "{k}");
        }
        let root = f["mounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["path"] == "/");
        let root = root.expect("a mount at /");
        assert!(root["owner_uid"].is_u64() && root["owner_gid"].is_u64());
        assert_eq!(root["mode"].as_str().unwrap().len(), 4);
    }

    /// C55: a mount's directory is reported with its own owner, group and
    /// mode, setgid bit included, not only the root's.
    #[test]
    fn a_directory_with_its_own_owner_group_and_mode_is_reported() {
        use std::os::unix::fs::{PermissionsExt, chown};
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("data");
        std::fs::create_dir(&p).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o2770)).unwrap();
        let (uid, gid) = if rustix::process::getuid().is_root() {
            (4242, 4343)
        } else {
            (
                rustix::process::getuid().as_raw(),
                rustix::process::getgid().as_raw(),
            )
        };
        if rustix::process::getuid().is_root() {
            chown(&p, Some(uid), Some(gid)).unwrap();
        } else {
            eprintln!("skipped the distinct owner and group: not root; checked the mode only");
        }
        let m = MountEntry {
            path: p.to_str().unwrap().into(),
            fstype: "ext4".into(),
            source: "/dev/x".into(),
            options: "rw".into(),
            super_options: "rw".into(),
        };
        let v = mount_json(&m);
        assert_eq!(v["owner_uid"], uid);
        assert_eq!(v["owner_gid"], gid);
        assert_eq!(v["mode"], "2770");
    }
}
