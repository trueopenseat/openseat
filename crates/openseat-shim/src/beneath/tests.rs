use super::*;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;

#[path = "../../tests/support/no_openat2.rs"]
mod no_openat2;

struct Tree {
    _tmp: tempfile::TempDir,
    /// Holds `outside/canary` beside `top`.
    base: PathBuf,
    top: PathBuf,
    dir: fs::File,
}

fn tree() -> Tree {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().to_path_buf();
    let top = base.join("top");
    fs::create_dir_all(top.join("sub")).unwrap();
    fs::create_dir(base.join("outside")).unwrap();
    fs::write(base.join("outside/canary"), "canary").unwrap();
    fs::write(top.join("file"), "text").unwrap();
    fs::write(top.join("sub/below"), "below").unwrap();
    Tree {
        dir: fs::File::open(&top).unwrap(),
        _tmp: tmp,
        base,
        top,
    }
}

fn os(name: &str) -> &OsStr {
    OsStr::new(name)
}

fn text(fd: OwnedFd) -> String {
    let mut text = String::new();
    fs::File::from(fd).read_to_string(&mut text).unwrap();
    text
}

fn fifo(path: &Path) {
    rustix::fs::mknodat(
        rustix::fs::CWD,
        path,
        FileType::Fifo,
        Mode::from_bits_truncate(0o666),
        0,
    )
    .unwrap();
}

#[test]
fn files_and_directories_are_opened_where_the_system_has_no_openat2() {
    let t = tree();
    no_openat2::without_openat2(|| {
        assert_eq!(text(open_file(&t.dir, os("file")).unwrap()), "text");
        let sub = open_dir(&t.dir, os("sub")).unwrap();
        assert_eq!(text(open_file(&sub, os("below")).unwrap()), "below");
        // A held directory is enough to go on from.
        let sub = hold(&t.dir, os("sub")).unwrap();
        assert_eq!(sub.kind(), FileType::Directory);
        assert_eq!(text(open_file(&sub, os("below")).unwrap()), "below");
        let found = open_in_root(&t.dir, Path::new("/sub/below")).unwrap();
        assert_eq!(text(found), "below");
    });
}

#[test]
fn a_name_that_is_not_one_plain_name_is_not_there() {
    let t = tree();
    for name in [
        "",
        ".",
        "..",
        "/",
        "sub/below",
        "../outside",
        "/etc",
        "a\0b",
        "none",
    ] {
        assert_eq!(
            hold(&t.dir, os(name)).unwrap_err(),
            OpenError::Absent,
            "{name:?}"
        );
    }
    let long = "n".repeat(300);
    assert_eq!(hold(&t.dir, os(&long)).unwrap_err(), OpenError::Absent);
    let file = hold(&t.dir, os("file")).unwrap();
    assert_eq!(hold(&file, os("x")).unwrap_err(), OpenError::Absent);
}

#[test]
fn no_link_is_followed() {
    let t = tree();
    for (name, target) in [
        ("out", "../outside"),
        ("canary", "../outside/canary"),
        ("passwd", "/etc/passwd"),
        ("inside", "file"),
        ("dangling", "nowhere"),
        ("magic", "/proc/self/exe"),
    ] {
        symlink(target, t.top.join(name)).unwrap();
        assert_eq!(
            hold(&t.dir, os(name)).unwrap_err(),
            OpenError::Link,
            "{name}"
        );
        assert_eq!(open_dir(&t.dir, os(name)).unwrap_err(), OpenError::Link);
        assert_eq!(open_file(&t.dir, os(name)).unwrap_err(), OpenError::Link);
    }
    // A link of the kernel's own.
    let own = fs::File::open("/proc/self").unwrap();
    assert_eq!(hold(&own, os("exe")).unwrap_err(), OpenError::Link);
    assert_eq!(hold(&own, os("root")).unwrap_err(), OpenError::Link);
}

#[test]
fn only_what_was_asked_for_is_opened_and_never_a_pipe_a_socket_or_a_device() {
    let t = tree();
    fifo(&t.top.join("pipe"));
    let _socket = std::os::unix::net::UnixListener::bind(t.top.join("sock")).unwrap();
    for (name, kind) in [("pipe", FileType::Fifo), ("sock", FileType::Socket)] {
        let held = hold(&t.dir, os(name)).unwrap();
        // Also when it is asked for by its kind.
        for wanted in [FileType::RegularFile, FileType::Directory, kind] {
            assert_eq!(
                held.open(wanted).unwrap_err(),
                OpenError::Kind(kind),
                "{name}"
            );
        }
    }
    let dev = fs::File::open("/dev").unwrap();
    // In some containers it is a mount of its own.
    match hold(&dev, os("null")) {
        Ok(null) => assert_eq!(
            null.open(FileType::CharacterDevice).unwrap_err(),
            OpenError::Kind(FileType::CharacterDevice)
        ),
        Err(error) => assert_eq!(error, OpenError::MountPoint),
    }
    assert_eq!(
        open_dir(&t.dir, os("file")).unwrap_err(),
        OpenError::Kind(FileType::RegularFile)
    );
    assert_eq!(
        open_file(&t.dir, os("sub")).unwrap_err(),
        OpenError::Kind(FileType::Directory)
    );
}

/// Whoever swaps a name between the look and the opening changes nothing:
/// the opening is of what was looked at.
#[test]
fn a_name_swapped_after_the_look_does_not_change_what_is_opened() {
    let t = tree();
    type Put = fn(&Tree);
    let put: [(&str, Put); 5] = [
        ("a link", |t| {
            symlink(t.base.join("outside/canary"), t.top.join("file")).unwrap();
        }),
        ("another file", |t| {
            fs::rename(t.base.join("outside/canary"), t.top.join("file")).unwrap();
        }),
        ("a pipe", |t| fifo(&t.top.join("file"))),
        ("a directory", |t| {
            fs::create_dir(t.top.join("file")).unwrap()
        }),
        ("nothing", |_| {}),
    ];
    for (what, put) in put {
        let t = tree();
        let held = hold(&t.dir, os("file")).unwrap();
        fs::remove_file(t.top.join("file")).unwrap();
        put(&t);
        let opened = held.open(FileType::RegularFile).unwrap();
        assert_eq!(text(opened), "text", "{what}");
    }
    let held = hold(&t.dir, os("sub")).unwrap();
    fs::rename(t.top.join("sub"), t.top.join("moved")).unwrap();
    symlink("../outside", t.top.join("sub")).unwrap();
    assert_eq!(text(open_file(&held, os("below")).unwrap()), "below");
    assert_eq!(
        open_file(&held, os("canary")).unwrap_err(),
        OpenError::Absent
    );
}

/// The look gives no right to read: the file's rights at the moment of the
/// opening decide.
#[test]
fn a_file_whose_rights_were_taken_after_the_look_is_not_opened() {
    use rustix::thread::{CapabilitySet, CapabilitySets, set_capabilities};
    let t = tree();
    let file = t.top.join("file");
    fs::set_permissions(&t.base, fs::Permissions::from_mode(0o755)).unwrap();
    let denied = std::thread::scope(|scope| {
        let ran = scope.spawn(|| {
            // Root's rights over files of others, on this thread alone.
            let none = CapabilitySets {
                effective: CapabilitySet::empty(),
                permitted: CapabilitySet::empty(),
                inheritable: CapabilitySet::empty(),
            };
            let held = hold(&t.dir, os("file")).unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
            set_capabilities(None, none).unwrap();
            held.open(FileType::RegularFile).unwrap_err()
        });
        ran.join().unwrap()
    });
    assert!(
        matches!(
            denied,
            OpenError::System {
                errno: Errno::ACCESS,
                ..
            }
        ),
        "{denied:?}"
    );
}

struct Mounted(PathBuf);

impl Mounted {
    fn bind(from: &Path, to: &Path) -> Mounted {
        let mut mount = std::process::Command::new("mount");
        let status = mount.arg("--bind").args([from, to]).status().unwrap();
        assert!(status.success(), "mount --bind {from:?} {to:?}");
        Mounted(to.to_path_buf())
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        let mut umount = std::process::Command::new("umount");
        let _ = umount.arg("-l").arg(&self.0).status();
    }
}

#[test]
fn a_mount_point_is_not_entered_also_one_of_the_same_file_system() {
    // Another file system, on every host.
    let top = fs::File::open("/").unwrap();
    assert_eq!(hold(&top, os("proc")).unwrap_err(), OpenError::MountPoint);
    if !rustix::process::getuid().is_root() {
        eprintln!("skipped: a bind mount needs root");
        return;
    }
    let t = tree();
    let _dir = Mounted::bind(&t.base.join("outside"), &t.top.join("sub"));
    let _file = Mounted::bind(&t.base.join("outside/canary"), &t.top.join("file"));
    assert_eq!(hold(&t.dir, os("sub")).unwrap_err(), OpenError::MountPoint);
    assert_eq!(
        open_file(&t.dir, os("file")).unwrap_err(),
        OpenError::MountPoint
    );
    // The whole tree may be a mount: what is in it is on the same one.
    let whole = Mounted::bind(&t.base.join("outside"), &t.base.join("outside"));
    let outside = fs::File::open(&whole.0).unwrap();
    assert_eq!(text(open_file(&outside, os("canary")).unwrap()), "canary");
    // A process with that root sees what is mounted in it.
    let found = open_in_root(&t.dir, Path::new("sub/canary")).unwrap();
    assert_eq!(text(found), "canary");
}

#[test]
fn a_kernel_that_does_not_name_the_mount_is_not_believed_to_say_it_is_the_same() {
    let t = tree();
    let ask = |mask| rustix::fs::statx(&t.dir, c"", AtFlags::EMPTY_PATH, mask).unwrap();
    let mut seen = ask(StatxFlags::TYPE | StatxFlags::MNT_ID);
    assert_eq!(said(&seen).unwrap().0, FileType::Directory);
    seen.stx_mask &= !StatxFlags::MNT_ID.bits();
    let error = said(&seen).unwrap_err();
    assert!(
        matches!(
            error,
            OpenError::System {
                errno: Errno::NOSYS,
                ..
            }
        ),
        "{error:?}"
    );
    assert!(error.to_string().contains("Linux 5.8"), "{error}");
}

/// The names a hostile process swaps while others open them.
#[test]
fn a_name_that_is_swapped_all_the_time_never_leads_out() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let t = tree();
    let over = AtomicBool::new(false);
    /// Ends the other thread also when this one fails.
    struct Over<'a>(&'a AtomicBool);
    impl Drop for Over<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    std::thread::scope(|scope| {
        let _over = Over(&over);
        scope.spawn(|| {
            let (link, name) = (t.top.join("link"), t.top.join("sub"));
            symlink(t.base.join("outside"), &link).unwrap();
            while !over.load(Ordering::Relaxed) {
                rustix::fs::renameat_with(
                    rustix::fs::CWD,
                    &link,
                    rustix::fs::CWD,
                    &name,
                    rustix::fs::RenameFlags::EXCHANGE,
                )
                .unwrap();
            }
        });
        let (mut links, mut opened) = (0, 0);
        for _ in 0..20_000 {
            match open_dir(&t.dir, os("sub")) {
                Ok(sub) => {
                    opened += 1;
                    assert_eq!(
                        open_file(&sub, os("canary")).unwrap_err(),
                        OpenError::Absent
                    );
                }
                Err(error) => {
                    links += 1;
                    assert_eq!(error, OpenError::Link);
                }
            }
        }
        assert!(links > 0 && opened > 0, "{links} {opened}");
    });
}

#[test]
fn in_a_root_links_are_followed_and_never_lead_out() {
    let t = tree();
    let link = |target: &str, name: &str| symlink(target, t.top.join(name)).unwrap();
    link("sub", "relative");
    link("/sub", "absolute");
    link("../../../../sub/below", "climbs");
    link("/../../sub/../sub/below", "climbs-from-the-top");
    link("absolute", "twice");
    symlink("../file", t.top.join("sub/up")).unwrap();
    symlink("..", t.top.join("sub/parent")).unwrap();
    symlink("/sub/below", t.top.join("sub/from-the-top")).unwrap();
    let find = |path: &str| open_in_root(&t.dir, Path::new(path)).map(text);
    for (path, found) in [
        ("file", "text"),
        ("/file", "text"),
        ("//sub/./below", "below"),
        ("relative/below", "below"),
        ("absolute/below", "below"),
        ("twice/below", "below"),
        ("climbs", "below"),
        ("climbs-from-the-top", "below"),
        ("sub/up", "text"),
        ("sub/from-the-top", "below"),
        // `..` after a link is the parent of where the link led.
        ("absolute/up", "text"),
        ("relative/parent/file", "text"),
        ("sub/../../../file", "text"),
    ] {
        assert_eq!(find(path).as_deref(), Ok(found), "{path}");
    }
    // Where a link would lead on the host, there is nothing in the root.
    link("../outside/canary", "out");
    link("/etc/passwd", "passwd");
    let canary = t.base.join("outside/canary");
    link(canary.to_str().unwrap(), "canary");
    for path in ["out", "passwd", "canary", "../outside/canary", "none/file"] {
        assert_eq!(find(path), Err(OpenError::Absent), "{path}");
    }
}

#[test]
fn in_a_root_a_path_has_an_end_and_ends_at_a_regular_file() {
    let t = tree();
    let link = |target: &str, name: &str| symlink(target, t.top.join(name)).unwrap();
    let find = |path: &str| open_in_root(&t.dir, Path::new(path)).map(text);
    link("loop", "loop");
    link("ping", "pong");
    link("pong", "ping");
    for path in ["loop", "ping", "loop/file"] {
        assert_eq!(find(path), Err(OpenError::Link), "{path}");
    }
    // As many links as the kernel follows, and one more.
    link("file", "l1");
    for n in 2..=MAX_LINKS + 1 {
        link(&format!("l{}", n - 1), &format!("l{n}"));
    }
    assert_eq!(find(&format!("l{MAX_LINKS}")).as_deref(), Ok("text"));
    let one_more = format!("l{}", MAX_LINKS + 1);
    assert_eq!(find(&one_more), Err(OpenError::Link));
    // Not a regular file, and a file on the way.
    fifo(&t.top.join("pipe"));
    link("pipe", "to-pipe");
    link("file/", "to-file-as-directory");
    let kind = |kind| Err(OpenError::Kind(kind));
    assert_eq!(find("to-pipe"), kind(FileType::Fifo));
    assert_eq!(find("sub"), kind(FileType::Directory));
    assert_eq!(find("/"), kind(FileType::Directory));
    assert_eq!(find("file/x"), kind(FileType::RegularFile));
    assert_eq!(find("file/.."), kind(FileType::RegularFile));
    assert_eq!(find("to-file-as-directory"), kind(FileType::RegularFile));
    // Deeper than is held open.
    let deep = "d/".repeat(MAX_ROOT_DEPTH + 1);
    fs::create_dir_all(t.top.join(&deep)).unwrap();
    fs::write(t.top.join(&deep).join("file"), "deep").unwrap();
    let error = find(&format!("{deep}file")).unwrap_err();
    assert!(matches!(error, OpenError::System { .. }), "{error:?}");
}

#[test]
fn in_a_root_the_kernels_own_links_are_not_followed() {
    // `/proc/self/root` leads to the root of the process itself.
    let top = fs::File::open("/").unwrap();
    let find = |path: &str| open_in_root(&top, Path::new(path)).map(|_| ());
    assert_eq!(find("proc/self/root/etc/passwd"), Err(OpenError::Link));
    assert_eq!(find("proc/thread-self/exe"), Err(OpenError::Link));
}
