//! `openseat-agent --copy-launcher <dest>` (stage 6, §2 "A content pod";
//! C68 (8)): what the first container of a content pod runs.
//!
//! The first tests run anywhere. The last, `as_in_a_pod`, is a host test:
//! it needs root, `unshare` and `setpriv`, and runs the program as it runs
//! in a pod: as a user that is not root and has no entry in any account
//! file, with no capability, a read-only root file system, the programs
//! in a read-only directory, and a memory-backed shared directory that
//! belongs to root and is writable by the pod's group. Without them the
//! test FAILS, as every host test does; only where
//! `OPENSEAT_SKIP_HOST_TESTS=1` is set does it say that it was skipped and
//! why, and pass.

use openseat_agent::copy::{CopyError, LAUNCHER_MODE, copy_launcher};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const AGENT: &str = env!("CARGO_BIN_EXE_openseat-agent");
const SKIP_VARIABLE: &str = "OPENSEAT_SKIP_HOST_TESTS";

/// A directory with a stand-in for the launcher (`source`) and a shared
/// directory (`shared`).
struct Place {
    dir: tempfile::TempDir,
}

impl Place {
    fn new() -> Place {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("shared")).unwrap();
        // More than one buffer of the copy, and not a multiple of it.
        let bytes: Vec<u8> = (0..200_003u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(dir.path().join("source"), bytes).unwrap();
        Place { dir }
    }
    fn source(&self) -> PathBuf {
        self.dir.path().join("source")
    }
    fn shared(&self) -> PathBuf {
        self.dir.path().join("shared")
    }
    fn dest(&self) -> PathBuf {
        self.shared().join("openseat-launcher")
    }
    /// The names in the shared directory, sorted.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.shared())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
    /// The program, as the pod's first container calls it, with the
    /// stand-in as the launcher.
    fn run(&self, dest: &Path) -> Output {
        Command::new(AGENT)
            .arg("--copy-launcher")
            .arg(dest)
            .arg("--launcher-source")
            .arg(self.source())
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

#[test]
fn the_copy_is_whole_and_executable_by_all() {
    let place = Place::new();
    let out = place.run(&place.dest());
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        std::fs::read(place.dest()).unwrap(),
        std::fs::read(place.source()).unwrap()
    );
    assert_eq!(mode(&place.dest()), LAUNCHER_MODE);
    // Nothing else is left in the directory.
    assert_eq!(place.names(), ["openseat-launcher"]);
}

#[test]
fn the_mode_does_not_depend_on_the_mask() {
    let place = Place::new();
    let out = Command::new("sh")
        .arg("-c")
        .arg("umask 077 && exec \"$@\"")
        .arg("sh")
        .arg(AGENT)
        .arg("--copy-launcher")
        .arg(place.dest())
        .arg("--launcher-source")
        .arg(place.source())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(mode(&place.dest()), 0o555);
}

#[test]
fn an_earlier_copy_is_replaced_by_a_new_file() {
    let place = Place::new();
    assert!(place.run(&place.dest()).status.success());
    let first = std::fs::metadata(place.dest()).unwrap().ino();
    // The earlier copy stays open, as a process that runs it would hold it.
    let held = std::fs::File::open(place.dest()).unwrap();
    std::fs::write(place.source(), b"a newer launcher").unwrap();
    let out = place.run(&place.dest());
    assert!(out.status.success(), "{out:?}");
    assert_eq!(std::fs::read(place.dest()).unwrap(), b"a newer launcher");
    assert_eq!(mode(&place.dest()), 0o555);
    // Replaced by name: the file that was there is not written to.
    assert_ne!(std::fs::metadata(place.dest()).unwrap().ino(), first);
    assert_eq!(held.metadata().unwrap().len(), 200_003);
    assert_eq!(place.names(), ["openseat-launcher"]);
}

#[test]
fn a_symbolic_link_at_the_destination_is_refused_and_not_followed() {
    let place = Place::new();
    let target = place.dir.path().join("target");
    std::fs::write(&target, b"untouched").unwrap();
    for to in [target.clone(), place.dir.path().join("absent")] {
        symlink(&to, place.dest()).unwrap();
        let out = place.run(&place.dest());
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(said.contains("is a symbolic link"), "{said}");
        // The link is as it was, and nothing was written through it.
        assert_eq!(std::fs::read_link(place.dest()).unwrap(), to);
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
        assert!(!place.dir.path().join("absent").exists());
        assert_eq!(place.names(), ["openseat-launcher"]);
        std::fs::remove_file(place.dest()).unwrap();
    }
}

#[test]
fn anything_but_a_regular_file_at_the_destination_is_refused() {
    let place = Place::new();
    // A directory, empty: `rename` alone would not have refused a file's
    // name, so the check comes first.
    std::fs::create_dir(place.dest()).unwrap();
    let out = place.run(&place.dest());
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("is a directory"));
    assert!(place.dest().is_dir());
    std::fs::remove_dir(place.dest()).unwrap();

    // A socket.
    let _socket = std::os::unix::net::UnixListener::bind(place.dest()).unwrap();
    let out = place.run(&place.dest());
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a regular file"));
    std::fs::remove_file(place.dest()).unwrap();

    // A named pipe.
    rustix::fs::mknodat(
        rustix::fs::CWD,
        place.dest(),
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .unwrap();
    let out = place.run(&place.dest());
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a regular file"));
    assert_eq!(place.names(), ["openseat-launcher"]);
}

#[test]
fn a_destination_that_names_no_file_is_refused() {
    let place = Place::new();
    // A file is at the destination, so that only the way the path is
    // written can be what refuses it.
    std::fs::write(place.dest(), b"as it was").unwrap();
    for dest in [
        place.shared().join(".."),
        PathBuf::from("/"),
        PathBuf::from("."),
        PathBuf::from(".."),
        PathBuf::from(format!("{}/", place.dest().display())),
        PathBuf::from(format!("{}/.", place.dest().display())),
        PathBuf::from(format!("{}/..", place.dest().display())),
        PathBuf::from(format!("{}/.", place.shared().display())),
        PathBuf::from(format!("{}/./", place.shared().display())),
    ] {
        let e = copy_launcher(&place.source(), &dest).unwrap_err();
        assert!(
            matches!(e, CopyError::Destination(_)),
            "{}: {e:?}",
            dest.display()
        );
    }
    assert_eq!(place.names(), ["openseat-launcher"]);
    assert_eq!(std::fs::read(place.dest()).unwrap(), b"as it was");
    // A name that only starts or ends with a dot is a file's name.
    let dotted = place.shared().join(".launcher.");
    copy_launcher(&place.source(), &dotted).unwrap();
    assert_eq!(mode(&dotted), LAUNCHER_MODE);
}

#[test]
fn a_missing_directory_or_launcher_fails_and_leaves_nothing() {
    let place = Place::new();
    let out = place.run(&place.dir.path().join("absent/openseat-launcher"));
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(!place.dir.path().join("absent").exists());

    // The launcher is not in the image.
    std::fs::remove_file(place.source()).unwrap();
    let out = place.run(&place.dest());
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot open the launcher"));
    // It is empty, or is a directory.
    std::fs::write(place.source(), b"").unwrap();
    let e = copy_launcher(&place.source(), &place.dest()).unwrap_err();
    assert!(matches!(e, CopyError::Source(_)), "{e}");
    std::fs::remove_file(place.source()).unwrap();
    std::fs::create_dir(place.source()).unwrap();
    let e = copy_launcher(&place.source(), &place.dest()).unwrap_err();
    assert!(matches!(e, CopyError::Source(_)), "{e}");
    assert!(place.names().is_empty());
}

#[test]
fn the_default_launcher_is_the_one_of_the_image() {
    // Without `--launcher-source` the launcher is read from its place in
    // the agent's image, which this machine does not have.
    assert_eq!(
        openseat_agent::copy::LAUNCHER_SOURCE,
        "/usr/local/bin/openseat-launcher"
    );
    if Path::new(openseat_agent::copy::LAUNCHER_SOURCE).exists() {
        return;
    }
    let place = Place::new();
    let out = Command::new(AGENT)
        .arg("--copy-launcher")
        .arg(place.dest())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(said.contains("/usr/local/bin/openseat-launcher"), "{said}");
    assert!(place.names().is_empty());
}

/// A file of the repository, as text.
fn repository_file(path: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn the_image_and_the_pod_builder_agree_with_the_copy_mode() {
    use openseat_agent::copy::{COPY_ARGUMENT, LAUNCHER_SOURCE};
    // The image puts the agent and the launcher where the mode and the
    // pod builder expect them.
    let image = repository_file("packaging/kubernetes/agent/Containerfile");
    for line in [
        "/out/usr/local/bin/openseat-agent; \\".to_owned(),
        format!("/out{LAUNCHER_SOURCE}; \\"),
        "COPY --from=build /out/ /".to_owned(),
    ] {
        assert!(image.contains(&line), "the Containerfile lacks `{line}`");
    }
    // The image starts the agent, and so does the pod's first container:
    // the first word of its command is the agent's program, and the mode's
    // word is the next, the first argument, where alone it is recognised.
    let agent = "/usr/local/bin/openseat-agent";
    let entry = format!("ENTRYPOINT [\"{agent}\"]");
    assert!(
        image.lines().any(|l| l == entry),
        "the Containerfile lacks `{entry}`"
    );
    let builder = repository_file("crates/openseat-exec/src/kubernetes/pod.rs");
    let words: String = builder.split_whitespace().collect::<Vec<_>>().join(" ");
    let command =
        format!("copy_launcher: vec![ \"{agent}\".to_owned(), \"{COPY_ARGUMENT}\".to_owned(), ],");
    assert!(
        words.contains(&command),
        "the pod builder lacks `{command}`"
    );
    assert!(openseat_agent::copy::is_copy_request(&[
        COPY_ARGUMENT,
        "/shared/openseat-launcher"
    ]));
    // The pod builder's defaults: the agent's program, the first
    // container's command, and the launcher's name in the shared
    // directory, which is its name in the image.
    let name = Path::new(LAUNCHER_SOURCE).file_name().unwrap();
    for text in [
        format!("agent: \"{agent}\".to_owned(),"),
        format!("\"{COPY_ARGUMENT}\".to_owned(),"),
        format!("launcher_name: \"{}\".to_owned(),", name.to_str().unwrap()),
    ] {
        assert!(builder.contains(&text), "the pod builder lacks `{text}`");
    }
}

#[test]
fn a_command_line_not_understood_is_status_two_and_copies_nothing() {
    let place = Place::new();
    let out = Command::new(AGENT)
        .arg("--copy-launcher")
        .arg(place.dest())
        .arg("more")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let out = Command::new(AGENT).arg("--copy-launcher").output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    // The mode's word anywhere but first belongs to the agent's own
    // command line, which does not know it: nothing is copied.
    let out = Command::new(AGENT)
        .arg("--launcher-source")
        .arg(place.source())
        .arg("--copy-launcher")
        .arg(place.dest())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(place.names().is_empty());
}

#[test]
fn a_directory_that_cannot_be_written_fails_and_leaves_nothing() {
    if rustix::process::geteuid().is_root() {
        // Root writes anywhere, so nothing is shown here; `as_in_a_pod`
        // shows this case as a user ("closed").
        eprintln!(
            "skipped: a_directory_that_cannot_be_written_fails_and_leaves_nothing: \
             this is root, which writes anywhere; as_in_a_pod shows the case as a user"
        );
        return;
    }
    let place = Place::new();
    std::fs::set_permissions(place.shared(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let out = place.run(&place.dest());
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(place.names().is_empty());
}

/// Why this machine cannot run the host test, or `None` when it can.
fn missing() -> Option<String> {
    if !rustix::process::geteuid().is_root() {
        return Some("the test must run as root (it mounts and changes user)".to_owned());
    }
    for tool in ["unshare", "setpriv"] {
        if Command::new(tool)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            return Some(format!("`{tool}` is not installed"));
        }
    }
    let can_mount = Command::new("unshare")
        .args(["--mount", "true"])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !can_mount {
        return Some("a mount namespace cannot be made here".to_owned());
    }
    None
}

/// What runs inside a mount namespace of its own, as root, with the
/// arguments `<dir> <agent> <uid> <gid> <other uid>`. It builds the pod's
/// places, makes the root file system and the programs read-only, and
/// then runs each case as the pod's user. Each case prints one line.
const POD_SCRIPT: &str = r#"
set -eu
dir=$1 agent=$2 uid=$3 gid=$4 other=$5
mount --make-rprivate /
mkdir "$dir/image" "$dir/shared" "$dir/closed"
# The image's programs: owned by root, read-only.
mount -t tmpfs -o mode=0755 tmpfs "$dir/image"
cp "$agent" "$dir/image/openseat-agent"
cp "$agent" "$dir/image/openseat-launcher"
chmod 0755 "$dir/image/openseat-agent" "$dir/image/openseat-launcher"
mount -o remount,ro "$dir/image"
# The shared directory: memory-backed, root's, writable by the group.
mount -t tmpfs -o mode=2775,gid="$gid" tmpfs "$dir/shared"
# A directory the pod's user cannot write.
mount -t tmpfs -o mode=0755 tmpfs "$dir/closed"
# A file of another user at a destination.
mkdir "$dir/shared/taken"
chmod 2775 "$dir/shared/taken"
echo other > "$dir/shared/taken/openseat-launcher"
chown "$other" "$dir/shared/taken/openseat-launcher"
mount -o remount,bind,ro /
if touch /openseat-copy-test 2>/dev/null; then echo "root-writable"; exit 1; fi

as_pod() {
    setpriv --reuid "$uid" --regid "$gid" --clear-groups \
        --inh-caps=-all --bounding-set=-all --no-new-privs "$@"
}
copy() {
    as_pod "$dir/image/openseat-agent" --copy-launcher "$1" \
        --launcher-source "$dir/image/openseat-launcher"
}

echo "caps $(as_pod grep -E '^Cap(Prm|Eff|Bnd):' /proc/self/status | tr -s '\t\n' ' ')"

rc=0; copy "$dir/shared/openseat-launcher" || rc=$?
echo "copy $rc $(stat -c '%a %u %g' "$dir/shared/openseat-launcher")"
cmp "$dir/image/openseat-launcher" "$dir/shared/openseat-launcher" && echo "same"
# The copy runs, as the pod's user: the stand-in is the agent itself,
# which answers a command line it does not understand with status 2.
rc=0; as_pod "$dir/shared/openseat-launcher" --copy-launcher 2>/dev/null || rc=$?
echo "runs $rc"

# A second run, as after a restart of the first container.
rc=0; copy "$dir/shared/openseat-launcher" || rc=$?
echo "again $rc $(stat -c '%a %u %g' "$dir/shared/openseat-launcher")"

rc=0; copy "$dir/shared/taken/openseat-launcher" 2>/dev/null || rc=$?
echo "taken $rc $(cat "$dir/shared/taken/openseat-launcher")"

rc=0; copy "$dir/closed/openseat-launcher" 2>/dev/null || rc=$?
echo "closed $rc $(ls -A "$dir/closed" | wc -l)"

echo "left $(ls -A "$dir/shared" | tr '\n' ' ')"
"#;

#[test]
fn as_in_a_pod() {
    if let Some(why) = missing() {
        if std::env::var_os(SKIP_VARIABLE).is_some_and(|v| v == "1") {
            eprintln!("skipped: as_in_a_pod: {why} ({SKIP_VARIABLE}=1)");
            return;
        }
        panic!("as_in_a_pod: {why}. Set {SKIP_VARIABLE}=1 to skip the host tests by name.");
    }
    // A user and a group with no entry in any account file, as a pod's
    // are; the group stands for the volume's group.
    let (uid, gid, other) = ("54321", "54322", "54323");
    let dir = tempfile::tempdir().unwrap();
    // The pod's user must reach what is under the directory.
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = Command::new("unshare")
        .args(["--mount", "sh", "-c", POD_SCRIPT, "sh"])
        .arg(dir.path())
        .args([AGENT, uid, gid, other])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let errors = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{said}\n{errors}");
    let lines: Vec<&str> = said.lines().collect();
    let zero = "0000000000000000";
    assert_eq!(
        lines,
        [
            format!("caps CapPrm: {zero} CapEff: {zero} CapBnd: {zero} ").as_str(),
            // Whole, mode 0555, the pod's user and the directory's group.
            "copy 0 555 54321 54322",
            "same",
            "runs 2",
            "again 0 555 54321 54322",
            // Another user's file is not replaced.
            "taken 1 other",
            // A directory it cannot write: a failure, and nothing left.
            "closed 1 0",
            "left openseat-launcher taken ",
        ],
        "{said}\n{errors}"
    );
}
