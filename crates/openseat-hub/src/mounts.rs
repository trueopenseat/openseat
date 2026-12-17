//! The system's mount table, read for a path (stage 5, piece 5.2b1; C71,
//! C76).
//!
//! [`of`] gives what the table says of the file system a path is on: its
//! kind, the major version of NFS, and its options, both those of the
//! mount and those of the file system. From them the Hub decides what no
//! trial on one node can show: [`MountFacts::refusals`] and
//! [`MountFacts::warnings`] are the table of §3.
//!
//! A build with the feature `test-hooks`, which no release has,
//! reads more lines from the file that [`GIVEN_VARIABLE`] names: the
//! tests give a mount table so (C117(9)). The lines are added to the
//! system's, and the longest mount point wins as always, so a given line
//! decides for the paths below its mount point alone.

use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// Names a file with more lines for the mount table, in the form of
/// `/proc/self/mountinfo`. Read only by a build with the feature
/// `test-hooks`.
pub const GIVEN_VARIABLE: &str = "OPENSEAT_TEST_MOUNTINFO";

/// What kind of file system a mount is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A file system of this machine.
    Local,
    Nfs,
    GlusterFs,
    /// A network file system that was not tried with several nodes.
    OtherNetwork,
}

/// What the mount table says of the file system a path is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountFacts {
    /// Where it is mounted.
    pub point: PathBuf,
    pub kind: Kind,
    /// The type as the table names it, for example `nfs4` or `ext4`.
    pub fs_type: String,
    /// The major version of NFS, where the table shows it.
    pub nfs_major: Option<u32>,
    /// The options of the mount and of the file system, in that order.
    pub options: Vec<String>,
    /// The mount's source as the table names it (`server:/export` for
    /// NFS), where the table is the machine's own.
    pub source: Option<String>,
    /// The root of the mount within its file system (the table's fourth
    /// field): `/` for the whole export, a sub-path for a bind of one.
    pub root: Option<String>,
}

/// The types of network file systems. A type that is not here counts as
/// local.
const NETWORK_TYPES: [&str; 26] = [
    "nfs",
    "nfs4",
    "fuse.glusterfs",
    "glusterfs",
    "cifs",
    "smb3",
    "smbfs",
    "ceph",
    "9p",
    "afs",
    "lustre",
    "gfs2",
    "ocfs2",
    "beegfs",
    "gpfs",
    "coda",
    "ncpfs",
    "orangefs",
    "pvfs2",
    "virtiofs",
    "fuse.sshfs",
    "fuse.s3fs",
    "fuse.gcsfuse",
    "fuse.juicefs",
    "fuse.rclone",
    "fuse.davfs",
];

fn kind_of(fs_type: &str) -> Kind {
    match fs_type {
        "nfs" | "nfs4" => Kind::Nfs,
        "fuse.glusterfs" | "glusterfs" => Kind::GlusterFs,
        other if NETWORK_TYPES.contains(&other) => Kind::OtherNetwork,
        _ => Kind::Local,
    }
}

/// One line of the table.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Mount {
    point: PathBuf,
    fs_type: String,
    mount_options: String,
    super_options: String,
    source: String,
    root: String,
}

/// The mounts of a text in the form of `/proc/self/mountinfo`, in order.
/// Octal escapes (`\040`) in a mount point are decoded.
fn mounts(mountinfo: &[u8]) -> Vec<Mount> {
    let mut out = Vec::new();
    for line in mountinfo.split(|b| *b == b'\n') {
        let fields: Vec<&[u8]> = line
            .split(|b| *b == b' ')
            .filter(|field| !field.is_empty())
            .collect();
        let Some(dash) = fields.iter().position(|f| *f == b"-") else {
            continue;
        };
        if dash < 6 || fields.len() < dash + 4 {
            continue;
        }
        out.push(Mount {
            point: PathBuf::from(std::ffi::OsString::from_vec(unescape(fields[4]))),
            mount_options: String::from_utf8_lossy(fields[5]).into_owned(),
            fs_type: String::from_utf8_lossy(fields[dash + 1]).into_owned(),
            super_options: String::from_utf8_lossy(fields[dash + 3]).into_owned(),
            source: String::from_utf8_lossy(fields[dash + 2]).into_owned(),
            root: String::from_utf8_lossy(&unescape(fields[3])).into_owned(),
        });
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

/// What `mountinfo` says of the file system that `path` is on: the mount
/// with the longest mount point that `path` is at or below; among equal
/// mount points the last line, which is the mount on top. `path` is
/// compared as it is written: the caller gives it without links.
pub fn of_in(mountinfo: &[u8], path: &Path) -> Option<MountFacts> {
    let mut best: Option<Mount> = None;
    for mount in mounts(mountinfo) {
        if !path.starts_with(&mount.point) {
            continue;
        }
        let longer = best.as_ref().is_none_or(|best| {
            mount.point.as_os_str().as_bytes().len() >= best.point.as_os_str().as_bytes().len()
        });
        if longer {
            best = Some(mount);
        }
    }
    let mount = best?;
    let mut facts = MountFacts::from_parts(
        mount.point,
        &mount.fs_type,
        &mount.mount_options,
        &mount.super_options,
    );
    facts.source = Some(mount.source).filter(|s| !s.is_empty());
    facts.root = Some(mount.root).filter(|s| !s.is_empty());
    Some(facts)
}

impl MountFacts {
    /// The facts of one line of a mount table, from its fields: also for
    /// a mount that another machine's table names (a pod's agent reports
    /// its own, stage 6 C29).
    pub fn from_parts(
        point: PathBuf,
        fs_type: &str,
        mount_options: &str,
        super_options: &str,
    ) -> MountFacts {
        let options: Vec<String> = mount_options
            .split(',')
            .chain(super_options.split(','))
            .filter(|option| !option.is_empty())
            .map(str::to_owned)
            .collect();
        let kind = kind_of(fs_type);
        let nfs_major = (kind == Kind::Nfs)
            .then(|| {
                options
                    .iter()
                    .find_map(|option| {
                        option
                            .strip_prefix("vers=")
                            .or_else(|| option.strip_prefix("nfsvers="))
                    })
                    .and_then(|version| version.split('.').next()?.parse().ok())
                    .or((fs_type == "nfs4").then_some(4))
            })
            .flatten();
        MountFacts {
            point,
            kind,
            fs_type: fs_type.to_owned(),
            nfs_major,
            options,
            source: None,
            root: None,
        }
    }

    /// Whether the mount has `option` among its own or its file system's.
    pub fn has_option(&self, option: &str) -> bool {
        self.has(option)
    }

    /// The value of an option written `key=value`.
    pub fn option_value(&self, key: &str) -> Option<&str> {
        self.value(key)
    }
}

/// More lines for the table, given in this process: for the tests of
/// this crate.
#[cfg(test)]
static GIVEN: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());

/// Adds lines to the mount table that this process reads.
#[cfg(test)]
pub fn give(lines: &str) {
    let mut given = GIVEN.lock().unwrap_or_else(|e| e.into_inner());
    given.extend_from_slice(lines.as_bytes());
    given.push(b'\n');
}

/// The mount table: the system's, and in a build for the tests the lines
/// given.
fn table() -> Vec<u8> {
    #[allow(unused_mut)]
    let mut table = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
    #[cfg(feature = "test-hooks")]
    if let Some(file) = std::env::var_os(GIVEN_VARIABLE)
        && let Ok(more) = std::fs::read(file)
    {
        table.push(b'\n');
        table.extend_from_slice(&more);
    }
    #[cfg(test)]
    {
        table.push(b'\n');
        table.extend_from_slice(&GIVEN.lock().unwrap_or_else(|e| e.into_inner()));
    }
    table
}

/// What the mount table says of the file system that `path` is on.
/// `path` is taken without its links when it exists; a path that does
/// not exist yet is judged by its nearest directory that does. `None`
/// when the table cannot be read or names no mount for the path.
///
/// This looks at the path (to resolve links). A caller on PostgreSQL
/// makes the call in a guarded thread.
pub fn of(path: &Path) -> Option<MountFacts> {
    let resolved = path
        .ancestors()
        .find_map(|at| {
            let real = std::fs::canonicalize(at).ok()?;
            Some(match path.strip_prefix(at) {
                Ok(rest) if !rest.as_os_str().is_empty() => real.join(rest),
                _ => real,
            })
        })
        .unwrap_or_else(|| path.to_owned());
    of_in(&table(), &resolved)
}

impl MountFacts {
    fn has(&self, option: &str) -> bool {
        self.options.iter().any(|found| found == option)
    }

    fn value(&self, key: &str) -> Option<&str> {
        self.options
            .iter()
            .find_map(|option| option.strip_prefix(key)?.strip_prefix('='))
    }

    /// Whether the file system is one of another machine.
    pub fn is_network(&self) -> bool {
        self.kind != Kind::Local
    }

    /// Whether the mount keeps locks on this machine alone: `nolock`, or
    /// `local_lock` other than `none`. Two machines then both get an
    /// exclusive lock.
    pub fn keeps_locks_locally(&self) -> Option<String> {
        if !self.is_network() {
            return None;
        }
        if self.has("nolock") {
            return Some("nolock".to_owned());
        }
        match self.value("local_lock") {
            Some(value) if value != "none" => Some(format!("local_lock={value}")),
            _ => None,
        }
    }

    /// Whether the mount is read-only: `ro` among the options of the
    /// mount or of the file system.
    pub fn is_read_only(&self) -> bool {
        self.has("ro")
    }

    /// The file system as a message names it.
    pub fn described(&self) -> String {
        match (&self.kind, self.nfs_major) {
            (Kind::Nfs, Some(major)) => format!("NFS {major} at {}", self.point.display()),
            (Kind::Nfs, None) => format!("NFS at {}", self.point.display()),
            _ => format!("{} at {}", self.fs_type, self.point.display()),
        }
    }

    /// What is refused for a data directory that nodes share (C71), each
    /// with its reason: `soft`; `nolock` or local locks; read-only.
    pub fn refusals(&self) -> Vec<String> {
        let mut out = Vec::new();
        let at = self.described();
        if self.is_network()
            && let Some(option) = ["soft", "softerr"].into_iter().find(|o| self.has(o))
        {
            out.push(format!(
                "{at} is mounted with `{option}`: a request that times out is then answered \
                 as an error or a short write, and a tree is left half written with nothing \
                 said. Mount it with `hard`"
            ));
        }
        if let Some(option) = self.keeps_locks_locally() {
            out.push(format!(
                "{at} is mounted with `{option}`: locks are kept on each machine alone, so two \
                 nodes both get an exclusive lock, and nothing tells the applications that \
                 lock files there. Mount it without `nolock` and with `local_lock=none`"
            ));
        }
        if self.is_read_only() {
            out.push(format!("{at} is mounted read-only"));
        }
        out
    }

    /// What is warned about and shown (C71): attribute times of 0, and a
    /// network file system that was not tried.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        let at = self.described();
        if self.is_network() {
            let zero = if self.has("noac") {
                Some("noac")
            } else if self.value("actimeo") == Some("0") {
                Some("actimeo=0")
            } else if self.value("acregmax") == Some("0") {
                Some("acregmax=0")
            } else {
                None
            };
            if let Some(option) = zero {
                out.push(format!(
                    "{at} is mounted with `{option}`: attributes of files are not kept, which \
                     is not wrong but slow. The start of a Python application can take a \
                     minute. The Hub needs no such option to see new names"
                ));
            }
        }
        let tried = match self.kind {
            Kind::Local | Kind::GlusterFs => true,
            Kind::Nfs => self.nfs_major.is_none_or(|major| major == 3 || major == 4),
            Kind::OtherNetwork => false,
        };
        if !tried {
            out.push(format!(
                "{at} is a network file system that was not tried with several nodes (tried: \
                 NFS 3, NFS 4 and GlusterFS). The trials of the start still decide"
            ));
        }
        // A file system in user space of a type the Hub does not know
        // (C123(7)): it may be a network one, and the Hub cannot tell.
        if self.kind == Kind::Local && self.fs_type.starts_with("fuse.") {
            out.push(format!(
                "{at} is a file system in user space of a type the Hub does not know \
                 (`{}`). It is taken for a local one: its options are not checked. If it \
                 reaches another machine, it was not tried with several nodes",
                self.fs_type
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NFS4: &str = "rw,relatime,vers=4.2,rsize=1048576,wsize=1048576,namlen=255,hard,\
                        proto=tcp,timeo=600,retrans=2,sec=sys,clientaddr=192.0.2.1,\
                        local_lock=none,addr=192.0.2.2";

    fn line(point: &str, mount_options: &str, fs_type: &str, super_options: &str) -> String {
        format!(
            "36 25 0:32 / {point} {mount_options} shared:1 - {fs_type} server:/export {super_options}\n"
        )
    }

    fn facts(mount_options: &str, fs_type: &str, super_options: &str) -> MountFacts {
        let table = format!(
            "{}{}",
            line("/", "rw,relatime", "ext4", "rw"),
            line("/srv/data", mount_options, fs_type, super_options)
        );
        of_in(table.as_bytes(), Path::new("/srv/data/hub")).expect("a mount is found")
    }

    #[test]
    fn a_mount_with_good_options_is_accepted() {
        let found = facts("rw,relatime", "nfs4", NFS4);
        assert_eq!(found.kind, Kind::Nfs);
        assert_eq!(found.nfs_major, Some(4));
        assert_eq!(found.point, Path::new("/srv/data"));
        assert!(found.refusals().is_empty(), "{:?}", found.refusals());
        assert!(found.warnings().is_empty(), "{:?}", found.warnings());
        assert!(found.options.contains(&"hard".to_owned()));
        assert!(found.options.contains(&"relatime".to_owned()));
    }

    #[test]
    fn soft_and_softerr_are_refused() {
        for option in ["soft", "softerr"] {
            let found = facts("rw", "nfs4", &NFS4.replace("hard", option));
            let refusals = found.refusals();
            assert_eq!(refusals.len(), 1, "{refusals:?}");
            assert!(refusals[0].contains(&format!("`{option}`")), "{refusals:?}");
        }
        // The letters inside another option are not the option.
        let found = facts("rw", "nfs4", &NFS4.replace("sec=sys", "sec=soft"));
        assert!(found.refusals().is_empty());
    }

    #[test]
    fn nolock_and_local_locks_are_refused() {
        let found = facts("rw", "nfs", "rw,vers=3,hard,nolock,local_lock=all");
        let refusals = found.refusals();
        assert_eq!(refusals.len(), 1, "{refusals:?}");
        assert!(refusals[0].contains("`nolock`"), "{refusals:?}");
        for value in ["all", "posix", "flock"] {
            let found = facts("rw", "nfs", &format!("rw,vers=3,hard,local_lock={value}"));
            let refusals = found.refusals();
            assert_eq!(refusals.len(), 1, "{refusals:?}");
            assert!(
                refusals[0].contains(&format!("`local_lock={value}`")),
                "{refusals:?}"
            );
            assert_eq!(
                found.keeps_locks_locally(),
                Some(format!("local_lock={value}"))
            );
        }
        let found = facts("rw", "nfs", "rw,vers=3,hard,local_lock=none");
        assert!(found.refusals().is_empty());
        assert_eq!(found.keeps_locks_locally(), None);
    }

    #[test]
    fn read_only_is_refused_in_either_field() {
        // Of the file system.
        let found = facts("rw,relatime", "nfs4", &NFS4.replace("rw,", "ro,"));
        assert_eq!(found.refusals().len(), 1);
        assert!(found.refusals()[0].contains("read-only"));
        // Of the mount alone, as a bind mount made read-only has it.
        let found = facts("ro,relatime", "nfs4", NFS4);
        assert_eq!(found.refusals().len(), 1);
        // A local file system too.
        let found = facts("ro", "ext4", "rw");
        assert_eq!(found.refusals().len(), 1);
        // `ro` inside another word is not the option.
        let found = facts("rw", "ext4", "rw,errors=remount-ro");
        assert!(found.refusals().is_empty());
    }

    #[test]
    fn attribute_times_of_zero_are_warned_about() {
        // As written in a test file, as the kernel shows it, and `noac`.
        for (options, named) in [
            ("actimeo=0", "actimeo=0"),
            ("acregmin=0,acregmax=0,acdirmin=0,acdirmax=0", "acregmax=0"),
            ("noac", "noac"),
        ] {
            let found = facts("rw", "nfs4", &format!("{NFS4},{options}"));
            assert!(found.refusals().is_empty(), "{options}");
            let warnings = found.warnings();
            assert_eq!(warnings.len(), 1, "{options}: {warnings:?}");
            assert!(warnings[0].contains(&format!("`{named}`")), "{warnings:?}");
        }
        // Attribute times of directories alone are not those of files.
        let found = facts("rw", "nfs4", &format!("{NFS4},acdirmin=0,acdirmax=0"));
        assert!(found.warnings().is_empty());
    }

    /// C123(7): `fuse.ceph` is no type the kernel shows, and a file
    /// system in user space that the Hub does not know is named in a
    /// warning, not taken for a local one without a word.
    #[test]
    fn an_unknown_file_system_in_user_space_is_named_in_a_warning() {
        for fs_type in ["fuse.ceph", "fuse.ceph-fuse", "fuse.mystery"] {
            let found = facts("rw", fs_type, "rw,user_id=0");
            assert_eq!(found.kind, Kind::Local, "{fs_type}");
            assert!(found.refusals().is_empty(), "{fs_type}");
            let warnings = found.warnings();
            assert_eq!(warnings.len(), 1, "{fs_type}: {warnings:?}");
            assert!(
                warnings[0].contains(&format!("`{fs_type}`")),
                "{warnings:?}"
            );
            assert!(warnings[0].contains("does not know"), "{warnings:?}");
        }
        // Types it knows, and a local file system, are not.
        for fs_type in ["fuse.glusterfs", "ext4", "fuseblk", "fuse.sshfs"] {
            let warnings = facts("rw", fs_type, "rw").warnings();
            assert!(
                warnings.iter().all(|w| !w.contains("does not know")),
                "{fs_type}: {warnings:?}"
            );
        }
    }

    #[test]
    fn what_was_tried_and_what_was_not() {
        for (fs_type, options, major) in [
            ("nfs", "rw,vers=3,hard", Some(3)),
            ("nfs", "rw,nfsvers=3,hard", Some(3)),
            ("nfs4", "rw,hard", Some(4)),
            ("nfs4", "rw,vers=4.1,hard", Some(4)),
            ("nfs", "rw,hard", None),
        ] {
            let found = facts("rw", fs_type, options);
            assert_eq!(found.kind, Kind::Nfs);
            assert_eq!(found.nfs_major, major, "{fs_type} {options}");
            assert!(found.warnings().is_empty(), "{fs_type} {options}");
        }
        let found = facts("rw", "fuse.glusterfs", "rw,user_id=0,group_id=0");
        assert_eq!(found.kind, Kind::GlusterFs);
        assert_eq!(found.nfs_major, None);
        assert!(found.warnings().is_empty());
        for fs_type in ["cifs", "ceph", "9p"] {
            let found = facts("rw", fs_type, "rw");
            assert_eq!(found.kind, Kind::OtherNetwork, "{fs_type}");
            assert!(found.is_network());
            let warnings = found.warnings();
            assert_eq!(warnings.len(), 1, "{fs_type}: {warnings:?}");
            assert!(warnings[0].contains("was not tried"), "{warnings:?}");
            assert!(found.refusals().is_empty(), "{fs_type}");
        }
        // An NFS of a version that was not tried.
        let found = facts("rw", "nfs", "rw,vers=2,hard");
        assert!(found.warnings()[0].contains("was not tried"));
        // A local file system is accepted with nothing said.
        for fs_type in ["ext4", "xfs", "btrfs", "tmpfs", "overlay", "zfs"] {
            let found = facts("rw", fs_type, "rw");
            assert_eq!(found.kind, Kind::Local);
            assert!(!found.is_network());
            assert!(found.warnings().is_empty() && found.refusals().is_empty());
        }
    }

    #[test]
    fn the_longest_mount_point_wins_and_escapes_are_decoded() {
        let table = format!(
            "{}{}{}{}{}",
            line("/", "rw", "ext4", "rw"),
            line("/srv", "rw", "xfs", "rw"),
            line("/srv/my\\040data", "rw", "nfs4", NFS4),
            line("/srv/my\\040data/local", "rw", "ext4", "rw"),
            line("/srv/my", "rw", "cifs", "rw"),
        );
        let of = |path: &str| of_in(table.as_bytes(), Path::new(path)).unwrap();
        assert_eq!(of("/srv/my data/hub").fs_type, "nfs4");
        assert_eq!(of("/srv/my data").point, Path::new("/srv/my data"));
        assert_eq!(of("/srv/my data/local/x").fs_type, "ext4");
        // A name that begins like a mount point is not below it.
        assert_eq!(of("/srv/my data2").fs_type, "xfs");
        assert_eq!(of("/srv/my/x").fs_type, "cifs");
        assert_eq!(of("/srv/other").fs_type, "xfs");
        assert_eq!(of("/etc").fs_type, "ext4");
        // The mount on top of another at the same place is the last line.
        let table = format!(
            "{}{}",
            line("/mnt", "rw", "ext4", "rw"),
            line("/mnt", "rw", "nfs4", NFS4)
        );
        assert_eq!(
            of_in(table.as_bytes(), Path::new("/mnt/a"))
                .unwrap()
                .fs_type,
            "nfs4"
        );
    }

    #[test]
    fn optional_fields_and_broken_lines() {
        // No optional field, several, and lines that are not mounts.
        let table = "36 25 0:32 / /a rw - ext4 /dev/sda1 rw\n\
                     37 25 0:33 / /b rw shared:1 master:2 - nfs4 server:/x rw,vers=4.0\n\
                     broken line\n\n\
                     38 25 0:34 / /c rw -\n";
        assert_eq!(
            of_in(table.as_bytes(), Path::new("/a")).unwrap().fs_type,
            "ext4"
        );
        assert_eq!(
            of_in(table.as_bytes(), Path::new("/b")).unwrap().nfs_major,
            Some(4)
        );
        assert!(of_in(table.as_bytes(), Path::new("/c")).is_none());
        assert!(of_in(b"", Path::new("/a")).is_none());
    }

    #[test]
    fn the_systems_table_names_a_mount_for_a_path_that_does_not_exist_yet() {
        let dir = tempfile::tempdir().unwrap();
        let found = of(&dir.path().join("not/yet/there")).expect("the table is read");
        assert!(!found.fs_type.is_empty());
        // Lines given in this process decide for the paths below them.
        let real = std::fs::canonicalize(dir.path()).unwrap();
        give(&line(
            &real.display().to_string(),
            "rw",
            "nfs",
            "rw,vers=3,nolock",
        ));
        let found = of(&dir.path().join("hub.db")).unwrap();
        assert_eq!(found.kind, Kind::Nfs);
        assert_eq!(found.keeps_locks_locally(), Some("nolock".to_owned()));
    }
}
