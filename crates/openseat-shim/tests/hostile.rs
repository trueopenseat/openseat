//! Hostile trees and archives (stage 4, piece 4.3-B).
//!
//! Each case is refused, naming the entry, and nothing outside the tree is
//! read, created or changed: a canary directory beside the tree, with a
//! file, a directory and a link, is compared before and after, the file's
//! content and its access, modification and change times included.
//!
//! Every test runs as any user, but the device, which needs root to make:
//! as another user it is skipped and says so, and with
//! `OPENSEAT_TEST_AS_ROOT` set it fails instead.

use openseat_shim::{Limits, Refusal, Summary, archive, walk};
use rustix::fs::{FileType, Mode, OFlags};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::Read;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

const SECRET: &[u8] = b"the canary's secret content";

const LIMITS: Limits = Limits {
    max_bytes: 1 << 30,
    max_entries: 100_000,
    max_depth: 128,
};

/// A tree and, beside it, the canary.
struct Scene {
    _dir: tempfile::TempDir,
    root: PathBuf,
    tree: PathBuf,
    outside: PathBuf,
    before: BTreeMap<PathBuf, String>,
}

/// Every entry beneath `dir` with its mode, owner, links, times and
/// content. Read with `O_NOATIME`, so that looking changes no time; a
/// link's own access time is left out, since reading its target sets it.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, String> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    let flags = OFlags::RDONLY | OFlags::NOATIME | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    while let Some(path) = stack.pop() {
        let fd = rustix::fs::open(&path, flags | OFlags::DIRECTORY, Mode::empty()).unwrap();
        for entry in rustix::fs::Dir::read_from(&fd).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_str().unwrap().to_owned();
            if name == "." || name == ".." {
                continue;
            }
            let path = path.join(&name);
            let stat =
                rustix::fs::statat(&fd, name.as_str(), rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
                    .unwrap();
            let kind = FileType::from_raw_mode(stat.st_mode);
            let (content, atime) = match kind {
                FileType::RegularFile => {
                    let file =
                        rustix::fs::openat(&fd, name.as_str(), flags, Mode::empty()).unwrap();
                    let mut content = Vec::new();
                    std::fs::File::from(file).read_to_end(&mut content).unwrap();
                    (content, format!("{}.{}", stat.st_atime, stat.st_atime_nsec))
                }
                FileType::Symlink => {
                    let target = rustix::fs::readlinkat(&fd, name.as_str(), Vec::new()).unwrap();
                    (target.into_bytes(), String::new())
                }
                _ => {
                    stack.push(path.clone());
                    (
                        Vec::new(),
                        format!("{}.{}", stat.st_atime, stat.st_atime_nsec),
                    )
                }
            };
            out.insert(
                path,
                format!(
                    "{:o} {} {} {atime} {}.{} {}.{} {:?}",
                    stat.st_mode,
                    stat.st_uid,
                    stat.st_nlink,
                    stat.st_mtime,
                    stat.st_mtime_nsec,
                    stat.st_ctime,
                    stat.st_ctime_nsec,
                    content
                ),
            );
        }
    }
    out
}

impl Scene {
    fn new() -> Scene {
        Scene::in_dir(tempfile::tempdir().unwrap())
    }

    fn in_dir(dir: tempfile::TempDir) -> Scene {
        let root = dir.path().to_path_buf();
        let tree = root.join("tree");
        let outside = root.join("outside");
        std::fs::create_dir(&tree).unwrap();
        std::fs::create_dir_all(outside.join("dir")).unwrap();
        std::fs::write(outside.join("canary"), SECRET).unwrap();
        std::fs::write(outside.join("dir/x"), SECRET).unwrap();
        std::os::unix::fs::symlink("canary", outside.join("link")).unwrap();
        // Times in the past, so that a read with `relatime` would show.
        for name in ["canary", "dir/x"] {
            let file = std::fs::File::options()
                .write(true)
                .open(outside.join(name))
                .unwrap();
            let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
            file.set_times(
                std::fs::FileTimes::new()
                    .set_accessed(old)
                    .set_modified(old),
            )
            .unwrap();
        }
        let before = snapshot(&outside);
        Scene {
            _dir: dir,
            root,
            tree,
            outside,
            before,
        }
    }

    fn open(&self, path: &Path) -> OwnedFd {
        rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap()
    }

    fn tree_fd(&self) -> OwnedFd {
        self.open(&self.tree)
    }

    /// Nothing outside the tree was read, created or changed, and nothing
    /// was made beside the tree and the canary.
    fn untouched(&self) {
        assert_eq!(snapshot(&self.outside), self.before, "the canary changed");
        let mut beside: Vec<_> = std::fs::read_dir(&self.root)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        beside.sort();
        assert!(
            beside
                .iter()
                .all(|n| ["tree", "outside", "into", "archive"].contains(&n.as_str())),
            "{beside:?}"
        );
    }

    fn check(&self) -> Result<Summary, Refusal> {
        walk::check(self.tree_fd().as_fd(), LIMITS)
    }

    fn pack(&self) -> (Result<Summary, Refusal>, Vec<u8>) {
        let mut out = Vec::new();
        let result = archive::pack(self.tree_fd().as_fd(), &mut out, LIMITS);
        (result, out)
    }

    /// The tree is refused by the check and by packing, naming `entry`.
    fn refused(&self, entry: &str, reason: &str) {
        let refusal = self.check().unwrap_err();
        assert_eq!(refusal.entry, entry, "{refusal}");
        assert!(refusal.reason.contains(reason), "{refusal}");
        let (packed, bytes) = self.pack();
        let refusal = packed.unwrap_err();
        assert_eq!(refusal.entry, entry, "{refusal}");
        assert!(!contains(&bytes, SECRET));
        self.untouched();
    }

    /// Unpacks `archive` into a fresh `into` beside the tree.
    fn unpack(&self, archive: &[u8], limits: Limits) -> Result<Summary, Refusal> {
        let into = self.root.join("into");
        let _ = std::fs::create_dir(&into);
        archive::unpack(&mut &archive[..], self.open(&into).as_fd(), limits)
    }

    fn unpack_refused(&self, archive: &[u8], entry: &str, reason: &str) {
        let refusal = self.unpack(archive, LIMITS).unwrap_err();
        assert_eq!(refusal.entry, entry, "{refusal}");
        assert!(refusal.reason.contains(reason), "{refusal}");
        self.untouched();
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

fn skip_unless_root(what: &str) -> bool {
    if is_root() {
        return false;
    }
    assert!(
        std::env::var_os("OPENSEAT_TEST_AS_ROOT").is_none(),
        "{what} needs root and OPENSEAT_TEST_AS_ROOT is set"
    );
    eprintln!("SKIPPED (needs root): {what}");
    true
}

/// Runs `f` on a thread and fails if it takes longer than `limit`: a walk
/// that opened a pipe would block for ever.
fn within<T: Send + 'static>(limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(f());
    });
    receive
        .recv_timeout(limit)
        .expect("blocked: a pipe was opened")
}

// ---------------------------------------------------------------- archives

/// One header of an archive, as a hostile writer makes it: any name, any
/// kind, any mode, any size.
fn raw_header(name: &[u8], kind: u8, mode: u32, size: u64, link: &[u8]) -> [u8; 512] {
    let mut h = [0u8; 512];
    let (prefix, rest) = if name.len() > 100 {
        let at = name.iter().take(156).rposition(|b| *b == b'/').unwrap();
        (&name[..at], &name[at + 1..])
    } else {
        (&[][..], name)
    };
    h[..rest.len()].copy_from_slice(rest);
    h[345..345 + prefix.len()].copy_from_slice(prefix);
    let octal = |h: &mut [u8; 512], at: usize, width: usize, value: u64| {
        let text = format!("{:0w$o}\0", value, w = width - 1);
        h[at..at + width].copy_from_slice(text.as_bytes());
    };
    octal(&mut h, 100, 8, u64::from(mode));
    octal(&mut h, 108, 8, 0);
    octal(&mut h, 116, 8, 0);
    octal(&mut h, 124, 12, size);
    octal(&mut h, 136, 12, 0);
    h[156] = kind;
    h[157..157 + link.len()].copy_from_slice(link);
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[148..156].copy_from_slice(b"        ");
    let sum: u64 = h.iter().map(|b| u64::from(*b)).sum();
    let text = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(text.as_bytes());
    h
}

/// An archive of these entries: (name, kind, mode, content, link).
/// An entry of a hand-made archive: name, kind, mode, content, link.
type RawEntry<'a> = (&'a [u8], u8, u32, &'a [u8], &'a [u8]);

fn archive_of(entries: &[RawEntry<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, kind, mode, content, link) in entries {
        out.extend_from_slice(&raw_header(name, *kind, *mode, content.len() as u64, link));
        out.extend_from_slice(content);
        out.resize(out.len().div_ceil(512) * 512, 0);
    }
    out.extend_from_slice(&[0u8; 1024]);
    out
}

#[test]
fn a_tree_round_trips_through_an_archive_with_modes_and_links_kept() {
    let scene = Scene::new();
    let t = &scene.tree;
    std::fs::create_dir_all(t.join("a/b")).unwrap();
    std::fs::write(t.join("a/run.sh"), b"#!/bin/sh\n").unwrap();
    std::fs::set_permissions(t.join("a/run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(t.join("a/b/private"), vec![7u8; 70_000]).unwrap();
    std::fs::set_permissions(
        t.join("a/b/private"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    std::fs::write(t.join("empty"), b"").unwrap();
    std::os::unix::fs::symlink("../outside/canary", t.join("a/out")).unwrap();
    std::fs::create_dir(t.join("ro")).unwrap();
    std::fs::write(t.join("ro/f"), b"f").unwrap();
    std::fs::set_permissions(t.join("ro"), std::fs::Permissions::from_mode(0o555)).unwrap();
    let long = "n".repeat(90);
    std::fs::create_dir_all(t.join(&long).join(&long)).unwrap();
    std::fs::write(t.join(&long).join(&long).join("deep"), b"deep").unwrap();

    let (packed, bytes) = scene.pack();
    let summary = packed.unwrap();
    assert_eq!(
        (summary.files, summary.links, summary.directories),
        (5, 1, 5)
    );
    assert!(!contains(&bytes, SECRET), "the link was followed");
    let unpacked = scene.unpack(&bytes, LIMITS).unwrap();
    assert_eq!(unpacked, summary);
    let into = scene.root.join("into");
    let mode = |p: &str| std::fs::symlink_metadata(into.join(p)).unwrap().mode() & 0o7777;
    assert_eq!(mode("a/run.sh"), 0o755);
    assert_eq!(mode("a/b/private"), 0o600);
    assert_eq!(mode("ro"), 0o555);
    assert_eq!(
        std::fs::read(into.join("a/b/private")).unwrap(),
        vec![7u8; 70_000]
    );
    assert_eq!(
        std::fs::read_link(into.join("a/out")).unwrap(),
        Path::new("../outside/canary")
    );
    assert_eq!(
        std::fs::read(into.join(&long).join(&long).join("deep")).unwrap(),
        b"deep"
    );
    std::fs::set_permissions(t.join("ro"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(into.join("ro"), std::fs::Permissions::from_mode(0o755)).unwrap();
    scene.untouched();
}

#[test]
fn a_link_leading_out_is_kept_as_a_link_and_never_followed() {
    let scene = Scene::new();
    std::os::unix::fs::symlink(scene.outside.join("canary"), scene.tree.join("file-out")).unwrap();
    std::os::unix::fs::symlink("../outside/dir", scene.tree.join("dir-out")).unwrap();
    let summary = scene.check().unwrap();
    assert_eq!((summary.links, summary.files), (2, 0));
    let (packed, bytes) = scene.pack();
    packed.unwrap();
    assert!(!contains(&bytes, SECRET));
    // Finishing the tree changes the links, never what they point to.
    walk::make_read_only(scene.tree_fd().as_fd()).unwrap();
    std::fs::set_permissions(&scene.tree, std::fs::Permissions::from_mode(0o755)).unwrap();
    scene.untouched();
    // Removing it removes the links' names only.
    walk::remove(scene.open(&scene.root).as_fd(), OsStr::new("tree")).unwrap();
    assert!(!scene.tree.exists());
    scene.untouched();
}

#[test]
fn an_archive_entry_beneath_a_link_leading_out_is_refused() {
    let scene = Scene::new();
    let target = scene.outside.join("dir");
    let target = target.as_os_str().as_encoded_bytes();
    for (second, kind) in [(&b"l/new"[..], b'0'), (b"l/newdir/", b'5'), (b"l/x", b'0')] {
        let content: &[u8] = if kind == b'5' { b"" } else { SECRET };
        let bytes = archive_of(&[
            (b"l", b'2', 0o777, b"", target),
            (second, kind, 0o644, content, b""),
        ]);
        let shown = String::from_utf8_lossy(second)
            .trim_end_matches('/')
            .to_owned();
        let shown = if kind == b'5' {
            format!("{shown}/")
        } else {
            shown
        };
        scene.unpack_refused(&bytes, &shown, "beneath a link");
        let _ = std::fs::remove_dir_all(scene.root.join("into"));
    }
}

#[test]
fn dot_dot_and_absolute_names_are_refused() {
    let scene = Scene::new();
    let absolute = scene.outside.join("new");
    let absolute = absolute.as_os_str().as_encoded_bytes();
    for name in [&b"../outside/new"[..], b"a/../../outside/new", b".."] {
        let bytes = archive_of(&[
            (b"a/", b'5', 0o755, b"", b""),
            (name, b'0', 0o644, SECRET, b""),
        ]);
        scene.unpack_refused(&bytes, &String::from_utf8_lossy(name), "`..`");
        let _ = std::fs::remove_dir_all(scene.root.join("into"));
    }
    let bytes = archive_of(&[(absolute, b'0', 0o644, SECRET, b"")]);
    scene.unpack_refused(&bytes, &String::from_utf8_lossy(absolute), "absolute");
    for name in [&b"a//b"[..], b"./a", b"a/./b"] {
        let bytes = archive_of(&[(name, b'0', 0o644, b"x", b"")]);
        scene.unpack_refused(&bytes, &String::from_utf8_lossy(name), "empty part");
        let _ = std::fs::remove_dir_all(scene.root.join("into"));
    }
}

#[test]
fn a_fifo_is_refused_without_blocking() {
    let scene = Scene::new();
    std::fs::create_dir(scene.tree.join("sub")).unwrap();
    rustix::fs::mknodat(
        scene.open(&scene.tree.join("sub")).as_fd(),
        "pipe",
        FileType::Fifo,
        Mode::from_bits_truncate(0o644),
        0,
    )
    .unwrap();
    let tree = scene.tree.clone();
    let refusal = within(Duration::from_secs(20), move || {
        let fd =
            rustix::fs::open(&tree, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty()).unwrap();
        let checked = walk::check(fd.as_fd(), LIMITS).unwrap_err();
        let packed = archive::pack(fd.as_fd(), &mut Vec::new(), LIMITS).unwrap_err();
        let finished = walk::make_read_only(fd.as_fd()).unwrap_err();
        (checked, packed, finished.to_string())
    });
    assert_eq!(refusal.0.entry, "sub/pipe");
    assert!(refusal.0.reason.contains("pipe"));
    assert_eq!(refusal.1.entry, "sub/pipe");
    assert!(refusal.2.contains("sub/pipe"), "{}", refusal.2);
    scene.untouched();
    let bytes = archive_of(&[(b"p", b'6', 0o644, b"", b"")]);
    scene.unpack_refused(&bytes, "p", "pipe");
}

#[test]
fn a_device_is_refused_and_never_made() {
    let scene = Scene::new();
    let bytes = archive_of(&[
        (b"null", b'3', 0o666, b"", b""),
        (b"disk", b'4', 0o666, b"", b""),
    ]);
    scene.unpack_refused(&bytes, "null", "device");
    let bytes = archive_of(&[(b"disk", b'4', 0o666, b"", b"")]);
    let _ = std::fs::remove_dir_all(scene.root.join("into"));
    scene.unpack_refused(&bytes, "disk", "device");
    assert_eq!(
        std::fs::read_dir(scene.root.join("into")).unwrap().count(),
        0
    );
    if skip_unless_root("a device in a tree") {
        return;
    }
    rustix::fs::mknodat(
        scene.tree_fd().as_fd(),
        "null",
        FileType::CharacterDevice,
        Mode::from_bits_truncate(0o666),
        rustix::fs::makedev(1, 3),
    )
    .unwrap();
    scene.refused("null", "device");
}

#[test]
fn a_set_user_id_file_is_refused_and_never_made() {
    let scene = Scene::new();
    std::fs::create_dir(scene.tree.join("bin")).unwrap();
    std::fs::write(scene.tree.join("bin/su"), b"x").unwrap();
    std::fs::set_permissions(
        scene.tree.join("bin/su"),
        std::fs::Permissions::from_mode(0o4755),
    )
    .unwrap();
    scene.refused("bin/su", "set-user-id");
    std::fs::set_permissions(
        scene.tree.join("bin/su"),
        std::fs::Permissions::from_mode(0o2755),
    )
    .unwrap();
    scene.refused("bin/su", "set-group-id");
    for mode in [0o4755, 0o2755, 0o6755] {
        let bytes = archive_of(&[(b"su", b'0', mode, b"x", b"")]);
        scene.unpack_refused(&bytes, "su", "set-user-id");
        let _ = std::fs::remove_dir_all(scene.root.join("into"));
    }
}

#[test]
fn a_hard_link_is_refused() {
    let scene = Scene::new();
    std::fs::hard_link(scene.outside.join("canary"), scene.tree.join("h")).unwrap();
    // The link adds a name to the canary: that is the "before".
    let scene = Scene {
        before: snapshot(&scene.outside),
        ..scene
    };
    scene.refused("h", "hard link");
    let finished = walk::make_read_only(scene.tree_fd().as_fd()).unwrap_err();
    assert!(finished.to_string().contains("`h`"), "{finished}");
    scene.untouched();
    let bytes = archive_of(&[(b"h", b'1', 0o644, b"", b"../outside/canary")]);
    scene.unpack_refused(&bytes, "h", "hard link");
}

#[test]
fn ten_thousand_levels_are_refused_and_removed() {
    let scene = Scene::new();
    // Made through descriptors: the path is longer than any path may be.
    let mut dir = scene.tree_fd();
    for _ in 0..10_000 {
        rustix::fs::mkdirat(&dir, "d", Mode::from_bits_truncate(0o755)).unwrap();
        dir = rustix::fs::openat(&dir, "d", OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())
            .unwrap();
    }
    rustix::fs::openat(
        &dir,
        "f",
        OFlags::WRONLY | OFlags::CREATE,
        Mode::from_bits_truncate(0o644),
    )
    .unwrap();
    drop(dir);
    let deepest_allowed = vec!["d"; 128].join("/");
    let refused = format!("{deepest_allowed}/d");
    let refusal = scene.check().unwrap_err();
    assert_eq!(refusal.entry, refused, "{refusal}");
    assert!(
        refusal.reason.contains("deeper than the 128 levels"),
        "{refusal}"
    );
    // An archive holds names of 255 bytes at most: packing stops sooner.
    let (packed, _) = scene.pack();
    let refusal = packed.unwrap_err();
    assert_eq!(refusal.entry, deepest_allowed, "{refusal}");
    assert!(
        refusal.reason.contains("longer than the 255 bytes"),
        "{refusal}"
    );
    scene.untouched();
    // Asked for more, the walk still stops at its ceiling.
    let deeper = Limits {
        max_depth: 100_000,
        ..LIMITS
    };
    let refusal = walk::check(scene.tree_fd().as_fd(), deeper).unwrap_err();
    assert_eq!(refusal.entry, refused);
    // Removal does not stop at any depth.
    walk::remove(scene.open(&scene.root).as_fd(), OsStr::new("tree")).unwrap();
    assert!(!scene.tree.exists());
    scene.untouched();
    // An archive cannot hold 10,000 levels (255 bytes a name); its limit
    // is the same.
    let name = vec!["d"; 20].join("/");
    let shallow = Limits {
        max_depth: 16,
        ..LIMITS
    };
    let dirs: Vec<Vec<u8>> = (1..=20)
        .map(|n| format!("{}/", vec!["d"; n].join("/")).into_bytes())
        .collect();
    let mut entries: Vec<RawEntry<'_>> = dirs
        .iter()
        .map(|d| (d.as_slice(), b'5', 0o755, &b""[..], &b""[..]))
        .collect();
    entries.push((name.as_bytes(), b'0', 0o644, b"x", b""));
    let bytes = archive_of(&entries);
    let refusal = scene.unpack(&bytes, shallow).unwrap_err();
    assert_eq!(refusal.entry, format!("{}/", vec!["d"; 17].join("/")));
    assert!(
        refusal.reason.contains("deeper than the 16 levels"),
        "{refusal}"
    );
    scene.untouched();
}

/// The peak of this process's resident memory, in KiB.
fn peak_kib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        .unwrap()
}

#[test]
fn a_million_entries_are_refused_past_the_limit_without_a_large_allocation() {
    // In memory where the system has it: a million names on a disk take
    // half a minute to make.
    let dir = tempfile::Builder::new()
        .tempdir_in("/dev/shm")
        .or_else(|_| tempfile::tempdir())
        .unwrap();
    let scene = Scene::in_dir(dir);
    let big = scene.tree.join("big");
    std::fs::create_dir(&big).unwrap();
    let big_fd = scene.open(&big);
    for n in 0..1_000_000u32 {
        rustix::fs::symlinkat("t", &big_fd, format!("{n}").as_str()).unwrap();
    }
    let before = peak_kib();
    let limits = Limits {
        max_entries: 1_000_000,
        ..LIMITS
    };
    // `big` itself is one entry: its millionth name is one too many.
    let refusal = walk::check(scene.tree_fd().as_fd(), limits).unwrap_err();
    assert!(refusal.entry.starts_with("big/"), "{refusal}");
    assert!(refusal.reason.contains("1000000 allowed"), "{refusal}");
    let (packed, _) = scene.pack();
    assert!(packed.unwrap_err().entry.starts_with("big/"));
    let grown = peak_kib().saturating_sub(before);
    assert!(grown < 64 * 1024, "the walk took {grown} KiB more");
    walk::remove(scene.open(&scene.root).as_fd(), OsStr::new("tree")).unwrap();
    scene.untouched();

    // An archive of a million entries stops being read at its limit.
    struct Endless {
        next: u32,
        block: Vec<u8>,
        read: u64,
    }
    impl Read for Endless {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.block.is_empty() {
                if self.next >= 1_000_000 {
                    return Ok(0);
                }
                self.block =
                    raw_header(format!("f{}", self.next).as_bytes(), b'0', 0o644, 0, b"").to_vec();
                self.next += 1;
            }
            let n = buf.len().min(self.block.len());
            buf[..n].copy_from_slice(&self.block[..n]);
            self.block.drain(..n);
            self.read += n as u64;
            Ok(n)
        }
    }
    let mut input = Endless {
        next: 0,
        block: Vec::new(),
        read: 0,
    };
    let into = scene.root.join("into");
    std::fs::create_dir(&into).unwrap();
    let few = Limits {
        max_entries: 1000,
        ..LIMITS
    };
    let refusal = archive::unpack(&mut input, scene.open(&into).as_fd(), few).unwrap_err();
    assert_eq!(refusal.entry, "f1000");
    assert!(input.read <= 1001 * 512, "{} bytes read", input.read);
    scene.untouched();
}

#[test]
fn a_name_with_a_newline_is_refused() {
    let scene = Scene::new();
    std::fs::write(scene.tree.join("bad\nname"), b"x").unwrap();
    scene.refused("bad\\nname", "control character");
    let bytes = archive_of(&[(b"a\nb", b'0', 0o644, b"x", b"")]);
    scene.unpack_refused(&bytes, "a\\nb", "control character");
    // A link whose target holds one is refused too.
    let bytes = archive_of(&[(b"l", b'2', 0o777, b"", b"x\ny")]);
    let _ = std::fs::remove_dir_all(scene.root.join("into"));
    scene.unpack_refused(&bytes, "l", "control character");
}

#[test]
fn a_hostile_size_allocates_nothing_and_is_refused() {
    let scene = Scene::new();
    // The header says 8 GiB; the archive ends at once.
    let mut bytes = raw_header(b"huge", b'0', 0o644, 0o77_777_777_777, b"").to_vec();
    bytes.extend_from_slice(b"short");
    scene.unpack_refused(&bytes, "huge", "larger than");
    let _ = std::fs::remove_dir_all(scene.root.join("into"));
    let roomy = Limits {
        max_bytes: u64::MAX,
        ..LIMITS
    };
    let refusal = scene.unpack(&bytes, roomy).unwrap_err();
    assert_eq!(refusal.entry, "huge");
    assert!(refusal.reason.contains("cut short"), "{refusal}");
    // Content on a directory, a name twice, a broken checksum, the end
    // missing.
    let _ = std::fs::remove_dir_all(scene.root.join("into"));
    scene.unpack_refused(
        &archive_of(&[(b"d/", b'5', 0o755, b"xx", b"")]),
        "d/",
        "content",
    );
    let _ = std::fs::remove_dir_all(scene.root.join("into"));
    let twice = archive_of(&[
        (b"a", b'0', 0o644, b"1", b""),
        (b"a", b'0', 0o644, b"2", b""),
    ]);
    scene.unpack_refused(&twice, "a", "twice");
    let _ = std::fs::remove_dir_all(scene.root.join("into"));
    let mut broken = archive_of(&[(b"a", b'0', 0o644, b"1", b"")]);
    broken[0] = b'b';
    scene.unpack_refused(&broken, "b", "checksum");
    let _ = std::fs::remove_dir_all(scene.root.join("into"));
    let unended = raw_header(b"a", b'0', 0o644, 0, b"").to_vec();
    scene.unpack_refused(&unended, "", "end marker");
}

#[test]
fn a_link_swapped_in_while_the_tree_is_read_is_never_followed() {
    let scene = Scene::new();
    let tree = scene.tree.clone();
    std::fs::create_dir(tree.join("sw")).unwrap();
    std::fs::write(tree.join("sw/x"), b"inside").unwrap();
    std::fs::create_dir(tree.join("held")).unwrap();
    std::os::unix::fs::symlink(scene.outside.join("dir"), tree.join("link")).unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let swapper = {
        let stop = stop.clone();
        let tree = tree.clone();
        std::thread::spawn(move || {
            // `sw` is a directory and a link to the canary's directory in
            // turn, swapped by atomic renames.
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = rustix::fs::renameat_with(
                    rustix::fs::CWD,
                    tree.join("sw").as_path(),
                    rustix::fs::CWD,
                    tree.join("link").as_path(),
                    rustix::fs::RenameFlags::EXCHANGE,
                );
            }
        })
    };
    let mut refused = 0;
    for _ in 0..300 {
        let (packed, bytes) = scene.pack();
        assert!(
            !contains(&bytes, SECRET),
            "the canary was read through a link"
        );
        if packed.is_err() {
            refused += 1;
        }
        let _ = walk::check(scene.tree_fd().as_fd(), LIMITS);
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    swapper.join().unwrap();
    eprintln!("{refused} of 300 packings were refused for a swap");
    scene.untouched();
}

#[test]
fn removing_never_follows_a_link_and_takes_only_names() {
    let scene = Scene::new();
    std::fs::create_dir_all(scene.tree.join("a/b")).unwrap();
    std::os::unix::fs::symlink(&scene.outside, scene.tree.join("a/out")).unwrap();
    std::fs::hard_link(scene.outside.join("canary"), scene.tree.join("a/b/h")).unwrap();
    rustix::fs::mknodat(
        scene.tree_fd().as_fd(),
        "p",
        FileType::Fifo,
        Mode::from_bits_truncate(0o644),
        0,
    )
    .unwrap();
    let root = scene.root.clone();
    within(Duration::from_secs(20), move || {
        let fd =
            rustix::fs::open(&root, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty()).unwrap();
        walk::remove(fd.as_fd(), OsStr::new("tree")).unwrap();
    });
    assert!(!scene.tree.exists());
    // The canary lost the name it had in the tree, nothing more.
    let after = snapshot(&scene.outside);
    assert_eq!(after.len(), scene.before.len());
    assert_eq!(std::fs::read(scene.outside.join("canary")).unwrap(), SECRET);
    assert!(walk::remove(scene.open(&scene.root).as_fd(), OsStr::new("..")).is_err());
    assert!(walk::remove(scene.open(&scene.root).as_fd(), OsStr::new("a/b")).is_err());
}

#[test]
fn unpacking_as_another_owner_gives_every_entry_to_it() {
    if skip_unless_root("unpacking as another owner") {
        return;
    }
    let scene = Scene::new();
    let bytes = archive_of(&[
        (b"d/", b'5', 0o750, b"", b""),
        (b"d/f", b'0', 0o640, b"x", b""),
        (b"d/l", b'2', 0o777, b"", b"/etc/passwd"),
    ]);
    let into = scene.root.join("into");
    std::fs::create_dir(&into).unwrap();
    archive::unpack_as(
        &mut &bytes[..],
        scene.open(&into).as_fd(),
        LIMITS,
        Some((12345, 23456)),
    )
    .unwrap();
    for name in ["d", "d/f", "d/l"] {
        let meta = std::fs::symlink_metadata(into.join(name)).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (12345, 23456), "{name}");
    }
    assert_ne!(
        std::fs::symlink_metadata("/etc/passwd").unwrap().uid(),
        12345
    );
    // And `give_to` gives a tree, links themselves only.
    walk::give_to(scene.open(&into).as_fd(), 3333, 4444).unwrap();
    for name in ["", "d", "d/f", "d/l"] {
        let meta = std::fs::symlink_metadata(into.join(name)).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (3333, 4444), "{name}");
    }
    scene.untouched();
}

#[test]
fn a_tree_is_made_read_only_and_the_callers() {
    let scene = Scene::new();
    std::fs::create_dir(scene.tree.join("lib")).unwrap();
    std::fs::write(scene.tree.join("lib/plain"), b"x").unwrap();
    std::fs::write(scene.tree.join("lib/tool"), b"x").unwrap();
    std::fs::set_permissions(
        scene.tree.join("lib/tool"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    walk::make_read_only(scene.tree_fd().as_fd()).unwrap();
    let mode = |p: &str| {
        std::fs::symlink_metadata(scene.tree.join(p))
            .unwrap()
            .mode()
            & 0o7777
    };
    assert_eq!(
        (mode(""), mode("lib"), mode("lib/plain"), mode("lib/tool")),
        (0o555, 0o555, 0o444, 0o555)
    );
    let me = rustix::process::geteuid().as_raw();
    assert_eq!(
        std::fs::metadata(scene.tree.join("lib/plain"))
            .unwrap()
            .uid(),
        me
    );
    for p in ["", "lib"] {
        std::fs::set_permissions(scene.tree.join(p), std::fs::Permissions::from_mode(0o755))
            .unwrap();
    }
    assert!(walk::is_empty(scene.open(&scene.tree.join("lib")).as_fd()).is_ok_and(|e| !e));
    std::fs::create_dir(scene.root.join("into")).unwrap();
    assert!(walk::is_empty(scene.open(&scene.root.join("into")).as_fd()).unwrap());
    walk::empty_dir(scene.tree_fd().as_fd()).unwrap();
    assert!(walk::is_empty(scene.tree_fd().as_fd()).unwrap());
    scene.untouched();
}

// ------------------------------------------------- after the review

/// A POSIX ACL in the kernel's form: version 2, then (tag, permissions,
/// id) for the owner, `extra` as a named user with rwx, the group, the
/// mask and others.
fn acl(extra: u32) -> Vec<u8> {
    let mut out = 2u32.to_le_bytes().to_vec();
    for (tag, perm, id) in [
        (0x01u16, 7u16, u32::MAX),
        (0x02, 7, extra),
        (0x04, 5, u32::MAX),
        (0x10, 7, u32::MAX),
        (0x20, 5, u32::MAX),
    ] {
        out.extend(tag.to_le_bytes());
        out.extend(perm.to_le_bytes());
        out.extend(id.to_le_bytes());
    }
    out
}

fn set_attribute(path: &Path, name: &str, value: &[u8]) -> rustix::io::Result<()> {
    rustix::fs::lsetxattr(path, name, value, rustix::fs::XattrFlags::empty())
}

fn has_attribute(path: &Path, name: &str) -> bool {
    let mut buf = [0u8; 256];
    rustix::fs::lgetxattr(path, name, &mut buf[..]).is_ok()
}

#[test]
fn a_finished_or_given_tree_loses_its_acls_and_a_user_attribute_is_refused() {
    let scene = Scene::new();
    std::fs::create_dir(scene.tree.join("lib")).unwrap();
    std::fs::write(scene.tree.join("lib/f"), b"x").unwrap();
    let file = scene.tree.join("lib/f");
    let dir = scene.tree.join("lib");
    match set_attribute(&file, "system.posix_acl_access", &acl(4242)) {
        Err(rustix::io::Errno::OPNOTSUPP) => {
            eprintln!("SKIPPED (no POSIX ACLs on this file system): the ACL part");
        }
        Err(e) => panic!("cannot set an ACL: {e}"),
        Ok(()) => {
            set_attribute(&dir, "system.posix_acl_default", &acl(4242)).unwrap();
            assert!(has_attribute(&file, "system.posix_acl_access"));
            walk::make_read_only(scene.tree_fd().as_fd()).unwrap();
            assert!(!has_attribute(&file, "system.posix_acl_access"));
            assert!(!has_attribute(&dir, "system.posix_acl_default"));
            for p in ["", "lib"] {
                std::fs::set_permissions(scene.tree.join(p), PermissionsExt::from_mode(0o755))
                    .unwrap();
            }
            std::fs::set_permissions(&file, PermissionsExt::from_mode(0o644)).unwrap();
            set_attribute(&file, "system.posix_acl_access", &acl(4242)).unwrap();
            let me = rustix::process::geteuid().as_raw();
            let group = rustix::process::getegid().as_raw();
            walk::give_to(scene.tree_fd().as_fd(), me, group).unwrap();
            assert!(!has_attribute(&file, "system.posix_acl_access"));
        }
    }
    match set_attribute(&file, "user.planted", b"x") {
        Err(rustix::io::Errno::OPNOTSUPP) => {
            eprintln!("SKIPPED (no user attributes on this file system): the attribute part");
        }
        Err(e) => panic!("cannot set an attribute: {e}"),
        Ok(()) => {
            let refused = walk::make_read_only(scene.tree_fd().as_fd()).unwrap_err();
            assert!(
                refused.to_string().contains("`lib/f`")
                    && refused.to_string().contains("user.planted"),
                "{refused}"
            );
            let me = rustix::process::geteuid().as_raw();
            let group = rustix::process::getegid().as_raw();
            let refused = walk::give_to(scene.tree_fd().as_fd(), me, group).unwrap_err();
            assert!(refused.to_string().contains("user.planted"), "{refused}");
        }
    }
    scene.untouched();
}

/// A bind mount made for a test, undone when dropped.
struct Mounted(PathBuf);

impl Mounted {
    fn bind(from: &Path, to: &Path) -> Mounted {
        let status = std::process::Command::new("mount")
            .arg("--bind")
            .args([from, to])
            .status()
            .unwrap();
        assert!(status.success(), "mount --bind {from:?} {to:?}");
        Mounted(to.to_path_buf())
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        let _ = std::process::Command::new("umount")
            .arg("-l")
            .arg(&self.0)
            .status();
    }
}

#[test]
fn mount_points_are_refused_by_check_and_by_remove() {
    if skip_unless_root("mounting onto names of a tree") {
        return;
    }
    let scene = Scene::new();
    // A file of another place bound onto a file of the tree.
    std::fs::write(scene.tree.join("f"), b"x").unwrap();
    let file_mount = Mounted::bind(&scene.outside.join("canary"), &scene.tree.join("f"));
    let refusal = scene.check().unwrap_err();
    assert_eq!(refusal.entry, "f", "{refusal}");
    assert!(refusal.reason.contains("mount point"), "{refusal}");
    drop(file_mount);
    // A directory of another place bound onto a directory: removing the
    // tree, or that directory itself, empties nothing there.
    std::fs::create_dir(scene.tree.join("d")).unwrap();
    let dir_mount = Mounted::bind(&scene.outside.join("dir"), &scene.tree.join("d"));
    let tree = scene.tree_fd();
    let refused = walk::remove(tree.as_fd(), OsStr::new("d")).unwrap_err();
    assert!(refused.to_string().contains("mount point"), "{refused}");
    let root = scene.open(&scene.root);
    assert!(walk::remove(root.as_fd(), OsStr::new("tree")).is_err());
    assert!(scene.outside.join("dir/x").exists());
    drop(dir_mount);
    scene.untouched();
}

#[test]
fn an_archive_is_unpacked_only_into_an_empty_directory() {
    let scene = Scene::new();
    let into = scene.root.join("into");
    std::fs::create_dir_all(into.join("d")).unwrap();
    let bytes = archive_of(&[(b"d/x", b'0', 0o644, b"x", b"")]);
    let refusal = scene.unpack(&bytes, LIMITS).unwrap_err();
    assert!(refusal.reason.contains("is not empty"), "{refusal}");
    assert!(!into.join("d/x").exists());
    scene.untouched();
}

// ------------------------------------------- attacks of the second review

/// S6: a sparse file of 512 MiB that takes no room is not written out as
/// 512 MiB of zeros; a small hole is.
#[test]
fn a_sparse_file_is_not_written_out_as_zeros() {
    let scene = Scene::new();
    std::fs::write(scene.tree.join("small"), b"x").unwrap();
    let small = std::fs::OpenOptions::new()
        .write(true)
        .open(scene.tree.join("small"))
        .unwrap();
    small.set_len(1024 * 1024).unwrap();
    let (packed, _) = scene.pack();
    assert!(packed.is_ok(), "{packed:?}");

    let big = std::fs::File::create(scene.tree.join("big")).unwrap();
    big.set_len(512 << 20).unwrap();
    assert!(
        big.metadata().unwrap().blocks() < 64,
        "the file system made it whole"
    );
    let started = std::time::Instant::now();
    let (packed, bytes) = scene.pack();
    let refusal = packed.unwrap_err();
    assert_eq!(refusal.entry, "big", "{refusal}");
    assert!(refusal.reason.contains("sparse"), "{refusal}");
    assert!(
        bytes.len() < 4 * 1024 * 1024,
        "{} bytes written",
        bytes.len()
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    scene.untouched();
}

/// S7: an archive that comes back to a directory it has left would write
/// into it after it was given its owner and mode.
#[test]
fn an_archive_that_comes_back_to_a_directory_it_left_is_refused() {
    let scene = Scene::new();
    let bytes = archive_of(&[
        (b"a/", b'5', 0o755, b"", b""),
        (b"a/x", b'0', 0o644, b"x", b""),
        (b"b/", b'5', 0o755, b"", b""),
        (b"a/y", b'0', 0o644, b"y", b""),
    ]);
    scene.unpack_refused(&bytes, "a/y", "has left already");
    assert!(!scene.root.join("into/a/y").exists());
}

/// S7: a second name of a link, outside the tree, is not changed by
/// giving the tree away: the link is refused.
#[test]
fn a_link_with_a_second_name_is_refused() {
    let scene = Scene::new();
    std::os::unix::fs::symlink("canary", scene.tree.join("l")).unwrap();
    std::fs::hard_link(scene.tree.join("l"), scene.outside.join("l2")).unwrap();
    assert_eq!(
        std::fs::symlink_metadata(scene.outside.join("l2"))
            .unwrap()
            .nlink(),
        2
    );
    let scene = Scene {
        before: snapshot(&scene.outside),
        ..scene
    };
    scene.refused("l", "hard link");
    let other = if is_root() {
        65534
    } else {
        rustix::process::getuid().as_raw()
    };
    let given = walk::give_to(scene.tree_fd().as_fd(), other, other).unwrap_err();
    assert!(given.to_string().contains("`l`"), "{given}");
    let finished = walk::make_read_only(scene.tree_fd().as_fd()).unwrap_err();
    assert!(finished.to_string().contains("`l`"), "{finished}");
    scene.untouched();
}

/// The owner of every entry beneath `dir`, the top left out.
fn owners_beneath(dir: &Path) -> BTreeMap<PathBuf, (u32, u32)> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in std::fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                stack.push(path.clone());
            }
            out.insert(
                path.strip_prefix(dir).unwrap().to_path_buf(),
                (meta.uid(), meta.gid()),
            );
        }
    }
    out
}

/// A move of a space (C117): a file whose every name lies in the tree and
/// a socket are given with [`walk::Allow::MOVE`], and still refused by the
/// rules alone; a walk stopped on its caller's word is finished by the
/// same walk repeated.
#[test]
fn a_move_gives_inner_hard_links_and_sockets_and_stops_when_asked() {
    if skip_unless_root("giving a tree to another user") {
        return;
    }
    let giver = walk::Ids {
        uid: 61_190,
        gid: 61_190,
    };
    let taker = walk::Ids {
        uid: 61_191,
        gid: 61_191,
    };
    let scene = Scene::new();
    std::fs::write(scene.tree.join("a"), b"a").unwrap();
    std::fs::create_dir(scene.tree.join("d")).unwrap();
    std::fs::hard_link(scene.tree.join("a"), scene.tree.join("d/b")).unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(scene.tree.join("s")).unwrap();
    for path in owners_beneath(&scene.tree).keys() {
        std::os::unix::fs::lchown(scene.tree.join(path), Some(giver.uid), Some(giver.gid)).unwrap();
    }
    let never = || false;
    let give = |change: bool, allow: walk::Allow, stop: &dyn Fn() -> bool| {
        walk::give_between(
            scene.tree_fd().as_fd(),
            Some(giver),
            taker,
            change,
            allow,
            stop,
        )
    };

    // The rules alone refuse both.
    let Err(walk::GiveError::Refused(refusal)) = give(false, walk::Allow::NONE, &never) else {
        panic!("the rules alone accepted a hard link and a socket");
    };
    assert!(
        refusal.reason.contains("hard link") || refusal.reason.contains("socket"),
        "{refusal}"
    );

    // Stopped part way, the tree stays as the walk left it, and the walk
    // repeated finishes it.
    let asked = std::cell::Cell::new(0);
    let late = || {
        asked.set(asked.get() + 1);
        asked.get() > 7
    };
    assert_eq!(
        give(true, walk::Allow::MOVE, &late),
        Err(walk::GiveError::Stopped)
    );
    assert!(
        owners_beneath(&scene.tree)
            .values()
            .any(|owner| *owner == (giver.uid, giver.gid)),
        "a stopped walk gave everything"
    );
    give(true, walk::Allow::MOVE, &never).unwrap();
    for (path, owner) in owners_beneath(&scene.tree) {
        assert_eq!(owner, (taker.uid, taker.gid), "{}", path.display());
    }

    // A name outside the tree stops the walk, before anything changes.
    std::fs::hard_link(scene.outside.join("canary"), scene.tree.join("h")).unwrap();
    std::os::unix::fs::lchown(scene.tree.join("h"), Some(taker.uid), Some(taker.gid)).unwrap();
    let scene = Scene {
        before: snapshot(&scene.outside),
        ..scene
    };
    for change in [false, true] {
        let Err(walk::GiveError::Refused(refusal)) = walk::give_between(
            scene.tree_fd().as_fd(),
            Some(taker),
            giver,
            change,
            walk::Allow::MOVE,
            &never,
        ) else {
            panic!("a hard link to a file outside the tree was given");
        };
        assert_eq!(refusal.entry, "h", "{refusal}");
        assert!(refusal.reason.contains("outside the tree"), "{refusal}");
        for (path, owner) in owners_beneath(&scene.tree) {
            assert_eq!(owner, (taker.uid, taker.gid), "{}", path.display());
        }
    }
    scene.untouched();
}

/// A link or a socket with a second name is refused by a move's walk too,
/// whether the name is inside the tree or outside, and when the second
/// name is made after the walk saw the entry (C118(3), J4).
#[test]
fn a_link_or_a_socket_with_a_second_name_is_refused_by_a_move() {
    if skip_unless_root("giving a tree to another user") {
        return;
    }
    let giver = walk::Ids {
        uid: 61_192,
        gid: 61_192,
    };
    let taker = walk::Ids {
        uid: 61_193,
        gid: 61_193,
    };
    let never = || false;
    for kind in ["link", "socket"] {
        let make = |path: &Path| {
            if kind == "link" {
                std::os::unix::fs::symlink("canary", path).unwrap();
            } else {
                drop(std::os::unix::net::UnixListener::bind(path).unwrap());
            }
            std::os::unix::fs::lchown(path, Some(giver.uid), Some(giver.gid)).unwrap();
        };
        // A second name inside the tree, and one outside.
        for second in ["inside", "outside"] {
            let scene = Scene::new();
            make(&scene.tree.join("e"));
            let other = if second == "inside" {
                scene.tree.join("e2")
            } else {
                scene.outside.join("e2")
            };
            std::fs::hard_link(scene.tree.join("e"), &other).unwrap();
            // The canary's snapshot reads files, and a socket is none.
            let watched = !(kind == "socket" && second == "outside");
            let scene = Scene {
                before: if watched {
                    snapshot(&scene.outside)
                } else {
                    BTreeMap::new()
                },
                ..scene
            };
            for change in [false, true] {
                let result = walk::give_between(
                    scene.tree_fd().as_fd(),
                    Some(giver),
                    taker,
                    change,
                    walk::Allow::MOVE,
                    &never,
                );
                let Err(walk::GiveError::Refused(refusal)) = result else {
                    panic!("a {kind} with a second name {second} was given: {result:?}");
                };
                assert!(refusal.reason.contains("hard link"), "{refusal}");
            }
            assert_eq!(
                std::fs::symlink_metadata(&other).unwrap().uid(),
                giver.uid,
                "{kind} {second}"
            );
            if watched {
                scene.untouched();
            }
        }
        // The second name is made after the walk looked at the entry and
        // before it gives it: the walk's own question before each entry
        // is the moment.
        let scene = Scene::new();
        make(&scene.tree.join("e"));
        let (entry, other) = (scene.tree.join("e"), scene.outside.join("late"));
        let asked = std::cell::Cell::new(0);
        let late = || {
            asked.set(asked.get() + 1);
            // The second question is the change pass's, for `e`.
            if asked.get() == 2 {
                std::fs::hard_link(&entry, &other).unwrap();
            }
            false
        };
        let result = walk::give_between(
            scene.tree_fd().as_fd(),
            Some(giver),
            taker,
            true,
            walk::Allow::MOVE,
            &late,
        );
        let Err(walk::GiveError::Refused(refusal)) = result else {
            panic!("a {kind} given a second name during the walk was given: {result:?}");
        };
        assert!(refusal.reason.contains("hard link"), "{refusal}");
        assert_eq!(
            std::fs::symlink_metadata(&other).unwrap().uid(),
            giver.uid,
            "{kind}"
        );
    }
}

/// The count of names keeps 32 bytes for each file with several names, up
/// to a bound; a tree just over it is refused before anything changes
/// (J6).
#[test]
fn a_tree_with_more_hard_linked_files_than_the_bound_is_refused() {
    if skip_unless_root("giving a tree to another user") {
        return;
    }
    let giver = walk::Ids {
        uid: 61_194,
        gid: 61_194,
    };
    let taker = walk::Ids {
        uid: 61_195,
        gid: 61_195,
    };
    let bound = walk::Allow {
        max_linked_files: 3,
        ..walk::Allow::MOVE
    };
    let never = || false;
    let scene = Scene::new();
    for n in 0..3 {
        let one = scene.tree.join(format!("f{n}"));
        std::fs::write(&one, b"x").unwrap();
        std::fs::hard_link(&one, scene.tree.join(format!("g{n}"))).unwrap();
    }
    for path in owners_beneath(&scene.tree).keys() {
        std::os::unix::fs::lchown(scene.tree.join(path), Some(giver.uid), Some(giver.gid)).unwrap();
    }
    // At the bound: taken.
    walk::give_between(
        scene.tree_fd().as_fd(),
        Some(giver),
        giver,
        false,
        bound,
        &never,
    )
    .unwrap();
    // One more: refused, and nothing changed.
    std::fs::write(scene.tree.join("f3"), b"x").unwrap();
    std::fs::hard_link(scene.tree.join("f3"), scene.tree.join("g3")).unwrap();
    std::os::unix::fs::lchown(scene.tree.join("f3"), Some(giver.uid), Some(giver.gid)).unwrap();
    let result = walk::give_between(
        scene.tree_fd().as_fd(),
        Some(giver),
        taker,
        true,
        bound,
        &never,
    );
    let Err(walk::GiveError::Refused(refusal)) = result else {
        panic!("a tree over the bound was given: {result:?}");
    };
    assert!(refusal.reason.contains("than the 3"), "{refusal}");
    assert!(refusal.reason.contains("copies"), "{refusal}");
    for (path, owner) in owners_beneath(&scene.tree) {
        assert_eq!(owner, (giver.uid, giver.gid), "{}", path.display());
    }
}

/// [C122(6); review N5] A removal's bound counts passes per directory, the
/// directories it enters and its time, for that removal alone: a tree of
/// many directories, each with few names, is removed within a bound of
/// few passes; the count of directories, when it is reached, gives up with
/// `TimedOut`, and what is left can be removed later.
#[test]
fn a_removal_bound_counts_passes_per_directory_and_directories() {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    for n in 0..600 {
        std::fs::create_dir_all(tree.join(format!("d{n}/e"))).unwrap();
        std::fs::write(tree.join(format!("d{n}/e/f")), b"x").unwrap();
    }
    let parent = || {
        rustix::fs::open(
            dir.path(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap()
    };
    // 1201 directories: the tree, 600 `d`, 600 `e`. Two passes over each
    // are enough; a global count of 1,024 passes was not (review N5).
    let short = walk::remove_within(
        parent().as_fd(),
        OsStr::new("tree"),
        walk::Bound::within(4, 1200, Duration::from_secs(60)),
    )
    .unwrap_err();
    assert_eq!(short.kind(), std::io::ErrorKind::TimedOut, "{short}");
    assert!(short.to_string().contains("(directories)"), "{short}");
    assert!(tree.exists(), "given up, not removed");
    walk::remove_within(
        parent().as_fd(),
        OsStr::new("tree"),
        walk::Bound::within(4, 1201, Duration::from_secs(60)),
    )
    .unwrap();
    assert!(!tree.exists());
    // Time, for the removal alone.
    std::fs::create_dir_all(tree.join("a")).unwrap();
    let late = walk::empty_dir_within(
        rustix::fs::open(
            &tree,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap()
        .as_fd(),
        walk::Bound::within(4, 100, Duration::ZERO),
    )
    .unwrap_err();
    assert_eq!(late.kind(), std::io::ErrorKind::TimedOut, "{late}");
    assert!(late.to_string().contains("(time)"), "{late}");
}
