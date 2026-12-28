//! The volumes of the `podman` kind (GX-27), through the shim's own binary
//! as a maintenance container runs it, and the hostile trees an app can
//! leave in one. As root, a volume has a group of its own; as another user,
//! that user's group, which is all it may give.

use openseat_shim::RefusalKind;
use openseat_shim::volume::{self, Found, MAX_MEASURE_DEPTH, Measured};
use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags};
use std::ffi::{OsStr, OsString};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

const ID: &str = "0195b1f0-0000-7000-8000-000000000001";
const OTHER: &str = "0195b1f0-0000-7000-8000-000000000002";

fn me() -> u32 {
    rustix::process::geteuid().as_raw()
}

fn group() -> u32 {
    match me() {
        0 => 61_001,
        _ => rustix::process::getegid().as_raw(),
    }
}

/// The directory of the volumes, and beside it what nobody may touch.
struct Scene {
    root: tempfile::TempDir,
    volumes: PathBuf,
    outside: PathBuf,
}

impl Scene {
    fn new() -> Scene {
        let root = tempfile::tempdir().unwrap();
        let (volumes, outside) = (root.path().join("volumes"), root.path().join("outside"));
        std::fs::create_dir(&volumes).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("kept"), "kept").unwrap();
        Scene {
            root,
            volumes,
            outside,
        }
    }

    fn maint(&self, args: &[&OsStr]) -> (i32, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_shim"))
            .arg("maint")
            .args(args)
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }

    fn at(&self, name: &str) -> PathBuf {
        self.volumes.join(name)
    }

    fn make(&self, name: &str, more: &[&str]) -> i32 {
        let (at, gid) = (self.at(name), group().to_string());
        let mut args = vec![OsStr::new("make-volume"), at.as_os_str(), OsStr::new(&gid)];
        args.extend(more.iter().map(OsStr::new));
        self.maint(&args).0
    }

    /// `check-volumes` of `wanted`, each with the scene's group.
    fn check(&self, wanted: &[&str]) -> i32 {
        let gid = group().to_string();
        let mut args = vec![OsStr::new("check-volumes"), self.volumes.as_os_str()];
        for name in wanted {
            args.extend([OsStr::new(name), OsStr::new(&gid)]);
        }
        self.maint(&args).0
    }

    /// `measure-volume`: its status, and the answer or the refusal.
    fn measure(&self, name: &str) -> (i32, String) {
        let op = tempfile::tempdir_in(self.root.path()).unwrap();
        let (at, answer, gid) = (self.at(name), op.path().join("size"), group().to_string());
        let (status, _) = self.maint(&[
            OsStr::new("measure-volume"),
            at.as_os_str(),
            OsStr::new(&gid),
            answer.as_os_str(),
        ]);
        let said = std::fs::read_to_string(&answer)
            .or_else(|_| std::fs::read_to_string(op.path().join("refusal")))
            .unwrap_or_default();
        (status, said)
    }

    fn remove(&self, name: &str) -> i32 {
        let at = self.at(name);
        self.maint(&[OsStr::new("remove-volume"), at.as_os_str()]).0
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.volumes)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn untouched(&self) {
        let kept = self.outside.join("kept");
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "kept");
        assert_eq!(std::fs::read_dir(&self.outside).unwrap().count(), 1);
    }
}

fn open(path: &Path) -> OwnedFd {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    rustix::fs::open(path, flags, Mode::empty()).unwrap()
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, PermissionsExt::from_mode(mode)).unwrap();
}

/// A volume is made with mode 2770 and its group, whatever the mask of the
/// container is; it is measured and removed, and no link in it is
/// followed. Mutations caught: the group not given; the mode given before
/// the group (which clears its bit); a second make that takes what is there;
/// a removal that answers the same when nothing was there.
#[test]
fn maintenance_makes_measures_and_removes_a_volume() {
    let s = Scene::new();
    assert_eq!(s.make(ID, &[]), 0);
    assert_eq!(s.names(), [ID], "nothing beside it");
    let made = std::fs::symlink_metadata(s.at(ID)).unwrap();
    assert_eq!(
        (made.uid(), made.gid(), made.mode() & 0o7777),
        (me(), group(), 0o2770)
    );
    assert_eq!(s.check(&[ID]), 0);

    let file = s.at(ID).join("file");
    std::fs::write(&file, "x".repeat(5000)).unwrap();
    assert_eq!(
        std::fs::metadata(&file).unwrap().gid(),
        group(),
        "what is made in it is of the group"
    );
    chmod(&file, 0o660);
    symlink(&s.outside, s.at(ID).join("out")).unwrap();
    symlink(s.outside.join("kept"), s.at(ID).join("kept")).unwrap();
    // One id is one volume, and it is left as it is.
    assert_eq!(s.make(ID, &[]), 4);
    assert_eq!(s.make(ID, &["--unconfirmed"]), 4);
    assert_eq!(s.names(), [ID]);
    assert_eq!(s.check(&[ID]), 0);

    let (status, said) = s.measure(ID);
    assert_eq!(status, 0, "{said}");
    let measured = Measured::parse(&said).unwrap_or_else(|| panic!("{said:?}"));
    assert_eq!((measured.files, measured.unshared), (3, 0), "{measured:?}");
    assert!((5000..1 << 20).contains(&measured.bytes), "{measured:?}");

    assert_eq!(s.make(OTHER, &[]), 0);
    std::fs::write(s.at(OTHER).join("other"), "other").unwrap();
    assert_eq!(s.remove(ID), 0);
    assert_eq!(s.remove(ID), 3, "there is none any more");
    assert_eq!(s.names(), [OTHER], "only that volume");
    assert_eq!(
        std::fs::read_to_string(s.at(OTHER).join("other")).unwrap(),
        "other"
    );
    assert_eq!(s.measure(ID).0, 3);
    s.untouched();
}

/// A volume that waits for its hard quota is none until it is confirmed,
/// also when the Hub is gone meanwhile; `check-volumes` says which of
/// several it is about, and why. Mutations caught: the mark not made; the
/// mark made after the directory; the place in the list left out.
#[test]
fn a_volume_is_mounted_only_once_its_quota_is_confirmed() {
    let s = Scene::new();
    assert_eq!(s.make(ID, &["--unconfirmed"]), 0);
    assert_eq!(s.make(OTHER, &[]), 0);
    // Empty, and with the owner, the group and the mode of a volume: so the
    // helper finds it when it sets the quota.
    assert_eq!(std::fs::read_dir(s.at(ID)).unwrap().count(), 0);
    assert_eq!(std::fs::metadata(s.at(ID)).unwrap().mode() & 0o7777, 0o2770);
    assert_eq!(s.check(&[ID]), 48);
    assert_eq!(s.check(&[OTHER, ID]), 49);
    let at = s.at(ID);
    let confirm = [OsStr::new("confirm-volume"), at.as_os_str()];
    for _ in 0..2 {
        assert_eq!(s.maint(&confirm).0, 0);
        assert_eq!(s.check(&[OTHER, ID]), 0);
    }
    assert_eq!(s.names(), [ID, OTHER]);

    // Removed while it waits, both go.
    assert_eq!(s.remove(ID), 0);
    assert_eq!(s.make(ID, &["--unconfirmed"]), 0);
    assert_eq!(s.remove(ID), 0);
    assert_eq!(s.names(), [OTHER]);
    // A crash between the mark and the directory: no volume was made, and
    // a new one is not taken for one that waits.
    std::fs::write(s.at(&format!("{ID}{}", volume::UNCONFIRMED)), "").unwrap();
    assert_eq!(s.check(&[ID]), 16);
    assert_eq!(s.make(ID, &[]), 0);
    assert_eq!(s.check(&[ID]), 0);
    assert_eq!(s.names(), [ID, OTHER]);

    // What is no volume.
    let third = "0195b1f0-0000-7000-8000-000000000003";
    assert_eq!(s.check(&[ID, OTHER, third]), 18);
    symlink(s.at(ID), s.at(third)).unwrap();
    assert_eq!(s.check(&[third]), 32, "a link to a volume");
    std::fs::remove_file(s.at(third)).unwrap();
    std::fs::create_dir(s.at(third)).unwrap();
    for mode in [0o700, 0o770, 0o2775] {
        chmod(&s.at(third), mode);
        assert_eq!(s.check(&[ID, third]), 33, "{mode:o}");
        assert_eq!(s.measure(third).0, 4, "{mode:o}");
    }
    // Another volume's group is not this one's.
    let dir = open(&s.volumes);
    let found = volume::look(dir.as_fd(), OsStr::new(ID), me(), group() + 1).unwrap();
    assert_eq!(found, Found::Else);
    // Not more than a space has, nor half a pair.
    assert_eq!(s.check(&[ID; 9]), 2);
    assert_eq!(s.check(&[]), 2);
}

/// A make that cannot give the group leaves neither the directory nor the
/// mark. Mutation caught: what was made is left.
#[test]
fn a_volume_that_cannot_be_made_leaves_nothing() {
    let s = Scene::new();
    let dir = open(&s.volumes);
    // No group at all; and one that another user than root may not give, as a
    // container has no group outside its own range.
    for group in [u32::MAX, if me() == 0 { u32::MAX } else { 0 }] {
        for waits in [false, true] {
            let e = volume::make(dir.as_fd(), OsStr::new(ID), me(), group, waits);
            assert!(e.is_err(), "{group} {waits}");
            assert_eq!(s.names(), Vec::<String>::new(), "{group} {waits}");
        }
    }
}

/// A removal that was cut off leaves no volume: nothing mounts what is left,
/// and the next removal takes it. Mutation caught: the mode left until the
/// end.
#[test]
fn a_removal_cut_off_leaves_no_volume_and_is_taken_up_again() {
    let s = Scene::new();
    assert_eq!(s.make(ID, &[]), 0);
    // One directory the removal cannot open, as another user than root; for
    // root, one that is changed under it below.
    std::fs::create_dir(s.at(ID).join("closed")).unwrap();
    std::fs::write(s.at(ID).join("closed/file"), "x").unwrap();
    if me() == 0 {
        // As the removal leaves it when it is killed after its first step.
        chmod(&s.at(ID), 0o700);
    } else {
        chmod(&s.at(ID).join("closed"), 0o000);
        assert_eq!(s.remove(ID), 1);
        chmod(&s.at(ID).join("closed"), 0o700);
    }
    assert_eq!(std::fs::metadata(s.at(ID)).unwrap().mode() & 0o7777, 0o700);
    assert_eq!(s.check(&[ID]), 32);
    assert_eq!(s.measure(ID).0, 4);
    assert_eq!(s.make(ID, &[]), 4, "its id is not given again");
    assert_eq!(s.remove(ID), 0);
    assert_eq!(s.names(), Vec::<String>::new());
}

/// What an app can leave in a volume is counted without being opened or
/// followed: a pipe, a socket, a device, a file with several names once,
/// names no text has; and is removed. Mutations caught: links followed; a
/// file with two names counted twice; a name with a line break as it is.
#[test]
fn a_hostile_volume_is_measured_and_removed_without_following_it() {
    let s = Scene::new();
    assert_eq!(s.make(ID, &[]), 0);
    let v = s.at(ID);
    std::fs::write(v.join("one"), "x".repeat(10_000)).unwrap();
    chmod(&v.join("one"), 0o660);
    for n in 0..5 {
        std::fs::hard_link(v.join("one"), v.join(format!("name{n}"))).unwrap();
    }
    rustix::fs::mknodat(
        CWD,
        v.join("pipe"),
        FileType::Fifo,
        Mode::from_bits_truncate(0o660),
        0,
    )
    .unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(v.join("socket")).unwrap();
    chmod(&v.join("socket"), 0o770);
    symlink("/", v.join("root")).unwrap();
    symlink(&s.outside, v.join("out")).unwrap();
    symlink("loop", v.join("loop")).unwrap();
    let odd = OsString::from(OsStr::from_bytes(b"line\nbreak\x1b[2J\xff"));
    std::fs::write(v.join(&odd), "").unwrap();
    chmod(&v.join(&odd), 0o600);
    std::fs::create_dir(v.join("mine")).unwrap();
    chmod(&v.join("mine"), 0o700);
    for n in 0..30 {
        std::fs::write(v.join(format!("mine/{n}")), "").unwrap();
        chmod(&v.join(format!("mine/{n}")), 0o600);
    }
    let (status, said) = s.measure(ID);
    assert_eq!(status, 0, "{said}");
    let found = Measured::parse(&said).unwrap_or_else(|| panic!("{said:?}"));
    // one, pipe, socket, three links, the odd name, thirty.
    assert_eq!(found.files, 37);
    assert_eq!(found.unshared, 32);
    assert_eq!(found.unshared_paths.len(), 20);
    assert!((10_000..200_000).contains(&found.bytes), "{found:?}");
    assert!(
        said.lines().count() == 21 && !said.contains('\x1b'),
        "{said:?}"
    );
    assert_eq!(s.remove(ID), 0);
    s.untouched();
    assert_eq!(s.names(), Vec::<String>::new());
}

/// Directories far in one another cost no more memory than the bound: the
/// measure refuses them, and the removal takes them. Mutation caught: no
/// bound on the depth.
#[test]
fn directories_too_deep_are_refused_by_a_measure_and_removed() {
    let s = Scene::new();
    assert_eq!(s.make(ID, &[]), 0);
    let mut at = open(&s.at(ID));
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    for depth in 1..=3000 {
        rustix::fs::mkdirat(&at, "deep", Mode::from_bits_truncate(0o770)).unwrap();
        at = rustix::fs::openat(&at, "deep", flags, Mode::empty()).unwrap();
        if depth == MAX_MEASURE_DEPTH - 1 {
            assert_eq!(s.measure(ID).0, 0, "as deep as a measure goes");
        }
    }
    let (status, said) = s.measure(ID);
    assert_eq!(status, 1);
    assert!(said.starts_with("limit:"), "{said}");
    assert!(said.contains("512 levels deep"), "{said}");
    let refusal = volume::measure(open(&s.at(ID)), group()).unwrap_err();
    assert_eq!(refusal.kind, RefusalKind::Limit);
    assert_eq!(s.remove(ID), 0);
}

/// A program that swaps a directory for a link, and moves directories
/// about, while the volume is measured: the measure never leaves it.
/// Mutation caught: a directory opened by its path, links followed.
#[test]
fn a_volume_that_changes_under_a_measure_is_never_left() {
    let s = Scene::new();
    assert_eq!(s.make(ID, &[]), 0);
    let v = s.at(ID);
    // Outside: far more than the volume ever holds.
    let far = s.root.path().join("far");
    std::fs::create_dir(&far).unwrap();
    for n in 0..200 {
        std::fs::write(far.join(n.to_string()), "").unwrap();
    }
    std::fs::create_dir(v.join("a")).unwrap();
    std::fs::write(v.join("a/file"), "").unwrap();
    symlink(&far, v.join("link")).unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let dir = open(&v);
            while !stop.load(Ordering::Relaxed) {
                let _ = rustix::fs::renameat_with(
                    &dir,
                    "a",
                    &dir,
                    "link",
                    rustix::fs::RenameFlags::EXCHANGE,
                );
            }
        });
        for _ in 0..2000 {
            let found = volume::measure(open(&v), group()).unwrap();
            assert!(found.files <= 4, "{found:?}");
        }
        stop.store(true, Ordering::Relaxed);
    });
    let dir = open(&s.volumes);
    assert!(volume::remove(dir.as_fd(), OsStr::new(ID)).unwrap());
    assert_eq!(std::fs::read_dir(&far).unwrap().count(), 200);
    assert!(
        rustix::fs::statat(&dir, ID, AtFlags::SYMLINK_NOFOLLOW).is_err(),
        "it is gone"
    );
}

/// A directory of the same file system that is mounted in a volume is
/// another's: it is not counted, and a removal refuses and leaves it.
/// Mutation caught: mounts told by the device alone.
#[test]
fn what_is_mounted_in_a_volume_is_not_the_volumes() {
    let s = Scene::new();
    assert_eq!(s.make(ID, &[]), 0);
    std::fs::create_dir(s.at(ID).join("place")).unwrap();
    // In a mount namespace of its own, so that the machine's stays.
    let mounted = |then: &[&OsStr]| {
        Command::new("unshare")
            .args(["--mount", "--propagation", "private", "sh", "-c"])
            .arg("mount --bind \"$0\" \"$1\" || exit 77; shift; exec \"$@\"")
            .arg(&s.outside)
            .arg(s.at(ID).join("place"))
            .args(then)
            .output()
            .unwrap()
    };
    if !mounted(&[OsStr::new("true")]).status.success() {
        eprintln!("SKIPPED: this host gives the test no mount namespace of its own");
        return;
    }
    let shim = OsStr::new(env!("CARGO_BIN_EXE_shim"));
    let (at, gid) = (s.at(ID), group().to_string());
    let answer = s.root.path().join("size");
    let measured = mounted(&[
        shim,
        OsStr::new("maint"),
        OsStr::new("measure-volume"),
        at.as_os_str(),
        OsStr::new(&gid),
        answer.as_os_str(),
    ]);
    assert!(measured.status.success(), "{measured:?}");
    let found = Measured::parse(&std::fs::read_to_string(&answer).unwrap()).unwrap();
    assert_eq!(found, Measured::default());
    let removed = mounted(&[
        shim,
        OsStr::new("maint"),
        OsStr::new("remove-volume"),
        at.as_os_str(),
    ]);
    assert_eq!(removed.status.code(), Some(1), "{removed:?}");
    s.untouched();
    assert_eq!(s.check(&[ID]), 32, "no volume from then on");
    assert_eq!(s.remove(ID), 0);
}

/// What a measure says is read back strictly.
#[test]
fn the_answer_of_a_measure_is_read_back_as_written() {
    let measured = Measured {
        bytes: 4096,
        files: 3,
        unshared: 2,
        unshared_paths: vec!["a b".into(), "c".into()],
    };
    assert_eq!(Measured::parse(&measured.to_text()), Some(measured));
    for bad in [
        "",
        "1 2 3",
        "1 2\n",
        "1 2 3 4\n",
        "-1 2 3\n",
        "1 2 0\npath\n",
        "1 2 3\n\n",
        "1 2 3\na\tb\n",
    ] {
        assert_eq!(Measured::parse(bad), None, "{bad:?}");
    }
    let many = format!("1 1 30\n{}", "p\n".repeat(21));
    assert_eq!(Measured::parse(&many), None);
}
