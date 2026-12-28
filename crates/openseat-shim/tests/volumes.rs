//! The volumes of the `podman` kind (GX-27), through the shim's own binary
//! as a maintenance container runs it, and the hostile trees an app can
//! leave in one. As root, a volume has a group of its own; as another user,
//! that user's group, which is all it may give.

use openseat_shim::RefusalKind;
use openseat_shim::volume::{self, Found, MAX_MEASURE_DEPTH, Measured};
use openseat_shim::walk::{self, Bound};
use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags};
use std::ffi::{OsStr, OsString};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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
    assert_eq!(s.check(&[ID]), 32);
    if me() == 0 {
        assert_eq!(s.measure(ID).0, 4);
    }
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

/// Renames `dir/name` until a listing of `dir` names it first, so that a
/// removal comes to it before the others; its name then.
fn put_first(dir: &Path, name: &str) -> PathBuf {
    let mut at = dir.join(name);
    for n in 0..20_000 {
        if std::fs::read_dir(dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
            == at
        {
            return at;
        }
        let next = dir.join(format!("{name}-{n}"));
        std::fs::rename(&at, &next).unwrap();
        at = next;
    }
    panic!("no name comes first");
}

/// The names that a removal gives what lies too deep were known before, so
/// files of these names, made by any writer, stopped every removal for ever.
/// Mutation caught: names without the random part.
#[test]
fn names_made_before_do_not_stop_a_removal() {
    let scene = Scene::new();
    assert_eq!(scene.make(ID, &[]), 0);
    let volume = scene.at(ID);
    for n in 1..=1100 {
        std::fs::write(volume.join(format!(".openseat-removing-{n}")), "").unwrap();
    }
    std::fs::create_dir_all(volume.join("deep").join("d/".repeat(80))).unwrap();
    put_first(&volume, "deep");
    assert_eq!(scene.remove(ID), 0);
    assert_eq!(scene.names(), Vec::<String>::new());
}

/// A directory that cannot be moved up, as when the volume is over its
/// quota, does not keep the rest: that may be what makes room. Only a pass
/// that removes nothing ends the removal, with the reason. Mutations caught:
/// the first failed move ends it; it is not told at the end.
#[test]
fn what_cannot_be_moved_does_not_keep_the_rest() {
    if me() == 0 {
        println!("SKIPPED: root moves everything");
        return;
    }
    let scene = Scene::new();
    assert_eq!(scene.make(ID, &[]), 0);
    let volume = scene.at(ID);
    let depth = openseat_shim::walk::MAX_REMOVE_DEPTH;
    std::fs::create_dir_all(volume.join("deep").join("d/".repeat(depth + 1))).unwrap();
    for n in 0..50 {
        std::fs::create_dir(volume.join(format!("dir{n}"))).unwrap();
        std::fs::write(volume.join(format!("dir{n}/file")), "").unwrap();
    }
    let deep = put_first(&volume, "deep");
    // A directory that its owner may not write to cannot change its parent.
    let stays = deep.join("d/".repeat(depth));
    chmod(&stays, 0o500);
    let at = scene.at(ID);
    let (status, said) = scene.maint(&[OsStr::new("remove-volume"), at.as_os_str()]);
    assert_ne!(status, 0);
    assert!(said.contains("move the directory"), "{said}");
    let left: Vec<_> = std::fs::read_dir(&volume)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(left, [deep], "the others are gone");
    chmod(&stays, 0o700);
    assert_eq!(scene.remove(ID), 0);
    assert_eq!(scene.names(), Vec::<String>::new());
}

/// More names that cannot be moved than one pass reads do not hide the
/// others. Mutation caught: every pass reads the same first names.
#[test]
fn many_that_cannot_be_moved_hide_no_other_name() {
    if me() == 0 {
        println!("SKIPPED: root moves everything");
        return;
    }
    const MANY: usize = 4200;
    let scene = Scene::new();
    assert_eq!(scene.make(ID, &[]), 0);
    let deep = scene.at(ID).join("d/".repeat(walk::MAX_REMOVE_DEPTH));
    std::fs::create_dir_all(&deep).unwrap();
    for n in 0..300 {
        std::fs::write(deep.join(format!("f{n}")), "").unwrap();
    }
    for n in 0..MANY {
        std::fs::create_dir_all(deep.join(format!("d{n}/x"))).unwrap();
        chmod(&deep.join(format!("d{n}")), 0o500);
    }
    assert_ne!(scene.remove(ID), 0);
    assert_eq!(std::fs::read_dir(&deep).unwrap().count(), MANY);
    for n in 0..MANY {
        chmod(&deep.join(format!("d{n}")), 0o700);
    }
    assert_eq!(scene.remove(ID), 0);
}

/// A volume of nothing but deep chains, over its quota: no move works, so no
/// removal can end. What the failed one leaves can be given more room, which
/// openseat-helper does for a directory with a volume's mode only, and is
/// still mounted by nobody, whatever its quota is said to be. Mutations
/// caught: the mode not given back; no mark; the mark gone with the quota's.
#[test]
fn a_volume_that_could_not_be_removed_can_get_more_room() {
    if me() == 0 {
        println!("SKIPPED: root moves everything");
        return;
    }
    let s = Scene::new();
    for more in [&[][..], &["--unconfirmed"]] {
        assert_eq!(s.make(ID, more), 0);
        let mut stays = Vec::new();
        for n in 0..20 {
            let chain = s.at(ID).join(format!("{n}-{}", "long".repeat(60)));
            let deep = chain.join("d/".repeat(walk::MAX_REMOVE_DEPTH + 1));
            std::fs::create_dir_all(&deep).unwrap();
            stays.push(chain.join("d/".repeat(walk::MAX_REMOVE_DEPTH)));
            chmod(stays.last().unwrap(), 0o500);
        }
        for _ in 0..2 {
            assert_eq!(s.remove(ID), 1);
            let mode = std::fs::metadata(s.at(ID)).unwrap().mode();
            assert_eq!(mode & 0o7777, volume::MODE);
            assert_eq!(s.check(&[ID]), 32);
            volume::confirm(open(&s.volumes).as_fd(), OsStr::new(ID)).unwrap();
            assert_eq!(s.check(&[ID]), 32);
        }
        assert_eq!(std::fs::read_dir(s.at(ID)).unwrap().count(), 20);
        for dir in stays {
            chmod(&dir, 0o700);
        }
        assert_eq!(s.remove(ID), 0);
        assert_eq!(s.names(), Vec::<String>::new());
    }
    // Without room for the mark, the mode says it.
    assert_eq!(s.make(ID, &[]), 0);
    std::fs::create_dir_all(s.at(ID).join("closed/dir")).unwrap();
    chmod(&s.at(ID).join("closed"), 0o500);
    std::os::unix::fs::symlink("nowhere", s.at(&format!("{ID}.removing"))).unwrap();
    assert_eq!(s.remove(ID), 1);
    assert_eq!(std::fs::metadata(s.at(ID)).unwrap().mode() & 0o7777, 0o700);
    chmod(&s.at(ID).join("closed"), 0o700);
    assert_eq!(s.remove(ID), 0);
    assert_eq!(s.names(), Vec::<String>::new());
    // A mark that a crash left says nothing of a new volume.
    std::fs::write(s.at(&format!("{ID}.removing")), "").unwrap();
    assert_eq!(s.make(ID, &[]), 0);
    assert_eq!(s.check(&[ID]), 0);
    std::fs::write(s.at(&format!("{OTHER}.removing")), "").unwrap();
    assert_eq!(s.remove(OTHER), 3);
    assert_eq!(s.names(), [ID]);
}

/// What still writes to a volume that is removed. It ends by itself, after
/// `names` names or a few seconds, whatever the removal does.
fn writes_for_a_while(volume: &Path, outside: &Path, names: u32) {
    let until = Instant::now() + Duration::from_secs(3);
    for n in 0..names {
        if Instant::now() > until {
            return;
        }
        let _ = std::fs::write(volume.join(format!("a/{}/b/f{n}", n % 200)), "");
        let _ = std::fs::create_dir(volume.join(format!("d{n}")));
        let _ = symlink(outside, volume.join(format!("l{n}")));
    }
}

/// Files that something still makes when the volume is removed: everything
/// goes, or the removal fails and the next one takes it up. One that is made
/// to end while the names still come says why. Nothing outside is touched.
#[test]
fn files_made_while_a_volume_is_removed() {
    const NAMES: u32 = 10_000;
    let scene = Scene::new();
    let mut given_up = None;
    for round in 0..8 {
        assert_eq!(scene.make(ID, &[]), 0);
        let volume = scene.at(ID);
        for n in 0..200 {
            std::fs::create_dir_all(volume.join(format!("a/{n}/b"))).unwrap();
        }
        std::thread::scope(|threads| {
            threads.spawn(|| writes_for_a_while(&volume, &scene.outside, NAMES));
            if round < 2 {
                let status = scene.remove(ID);
                assert!(status == 0 || volume.exists(), "{status}");
            } else if given_up.is_none() {
                let bound = Bound::within(u64::MAX, u64::MAX, Duration::from_millis(50));
                let volumes = open(&scene.volumes);
                given_up = walk::remove_within(volumes.as_fd(), OsStr::new(ID), bound).err();
            }
        });
        scene.remove(ID);
        assert_eq!(scene.names(), Vec::<String>::new());
        assert!(scene.outside.join("kept").exists());
    }
    let given_up = given_up.expect("a removal that ends before the names do");
    assert_eq!(given_up.kind(), std::io::ErrorKind::TimedOut);
    let said = given_up.to_string();
    assert!(said.contains("something keeps adding to it"), "{said}");
}

/// The paths a measure names go to people: no character that turns the
/// direction of a text is left in them, nor taken from an answer.
#[test]
fn a_path_cannot_turn_the_text_it_is_shown_in() {
    let scene = Scene::new();
    assert_eq!(scene.make(ID, &[]), 0);
    let turned = "\u{202e}gpj.exe\u{2066}\u{200f}\u{61c}";
    std::fs::write(scene.at(ID).join(turned), "").unwrap();
    chmod(&scene.at(ID).join(turned), 0o600);
    let (status, said) = scene.measure(ID);
    assert_eq!(status, 0, "{said}");
    let paths = Measured::parse(&said).unwrap().unshared_paths;
    assert_eq!(paths, ["\u{fffd}gpj.exe\u{fffd}\u{fffd}\u{fffd}"]);
    assert!(Measured::parse(&format!("1 1 1\n{turned}\n")).is_none());
}
