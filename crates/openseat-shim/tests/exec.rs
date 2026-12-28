//! The shim's binary run as a child (stage 4, piece 4.3-B): `exec`,
//! `relay`, `maint`, `probe` and `selftest`, and the exit record read as
//! claims.
//!
//! Run here, the shim is not the first process of a pid namespace: it
//! makes itself the reaper of its descendants instead, which is how the
//! tests see that every child is reaped.

use openseat_shim::{envfile, exit};
use rustix::fs::{FileType, Mode, OFlags};
use rustix::io::Errno;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// The shim tested: the one Cargo built for these tests, or the one
/// `OPENSEAT_TEST_SHIM` names (the static build, for instance).
static SHIM: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    std::env::var("OPENSEAT_TEST_SHIM").unwrap_or_else(|_| env!("CARGO_BIN_EXE_shim").to_owned())
});

/// A runtime directory with an environment file, and a log file.
struct Run {
    _dir: tempfile::TempDir,
    run: PathBuf,
    log: PathBuf,
    out: PathBuf,
}

fn dir_fd(path: &Path) -> OwnedFd {
    rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .unwrap()
}

impl Run {
    fn new(vars: &[(&str, &str)]) -> Run {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("run");
        std::fs::create_dir(&run).unwrap();
        let log = dir.path().join("log");
        std::fs::write(&log, b"").unwrap();
        let out = dir.path().join("out");
        let mut all: BTreeMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        all.insert("OUT".to_owned(), out.display().to_string());
        all.insert("ENVFILE".to_owned(), run.join("env").display().to_string());
        envfile::write(dir_fd(&run).as_fd(), "env", &all, 0o600).unwrap();
        Run {
            _dir: dir,
            run,
            log,
            out,
        }
    }

    /// Writes the environment file again, as `new` did: after a file
    /// system was mounted onto the runtime directory.
    fn write_env(&self) {
        let all = BTreeMap::from([
            ("OUT".to_owned(), self.out.display().to_string()),
            (
                "ENVFILE".to_owned(),
                self.run.join("env").display().to_string(),
            ),
        ]);
        envfile::write(dir_fd(&self.run).as_fd(), "env", &all, 0o600).unwrap();
    }

    fn command(&self, extra: &[&str], command: &[&str]) -> Command {
        let mut c = Command::new(&*SHIM);
        c.arg("exec")
            .arg("--env")
            .arg(self.run.join("env"))
            .arg("--log")
            .arg(&self.log)
            .arg("--exit")
            .arg(self.run.join("exit"))
            .args(extra)
            .arg("--")
            .args(command)
            // Not passed on: only PATH and LANG of the shim's own are.
            .env("SHIM_TEST_NOT_PASSED", "leak")
            .env("PATH", "/usr/bin:/bin");
        c
    }

    fn sh(&self, script: &str) -> Output {
        self.command(&[], &["/bin/sh", "-c", script])
            .output()
            .unwrap()
    }

    fn out(&self) -> String {
        std::fs::read_to_string(&self.out).unwrap_or_default()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap()
    }

    fn record(&self) -> exit::ExitRecord {
        exit::read_claims(
            dir_fd(&self.run).as_fd(),
            "exit",
            rustix::process::geteuid().as_raw(),
        )
        .unwrap()
    }
}

fn alive(pid: i32) -> bool {
    // A zombie is not alive: its state is `Z`.
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|stat| {
            let state = stat.rsplit(')').next().unwrap_or("").trim_start();
            !state.starts_with('Z')
        })
        .unwrap_or(false)
}

#[test]
fn the_variables_reach_the_command_and_the_file_is_gone_before_it_starts() {
    let b = Run::new(&[("SECRET", "s3cret value\nwith a line")]);
    let output = b.sh(
        r#"printf '%s' "$SECRET" > "$OUT"; if [ -e "$ENVFILE" ]; then echo ' present' >> "$OUT"; fi; env | cut -d= -f1 | sort > "$OUT.names""#,
    );
    assert!(output.status.success(), "{output:?} {}", b.log());
    assert_eq!(b.out(), "s3cret value\nwith a line");
    assert!(!b.run.join("env").exists());
    let names = std::fs::read_to_string(format!("{}.names", b.out.display())).unwrap();
    assert!(!names.contains("SHIM_TEST_NOT_PASSED"), "{names}");
    assert!(names.lines().any(|n| n == "PATH"), "{names}");
    // The shim's own messages hold none of them.
    assert!(!String::from_utf8_lossy(&output.stderr).contains("s3cret"));
    assert!(!b.log().contains("s3cret"));
}

#[test]
fn the_workload_has_the_mask_0007() {
    let b = Run::new(&[]);
    let output = b.sh(r#"umask > "$OUT"; : > "$OUT.made""#);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(b.out().trim(), "0007");
    let made = std::fs::metadata(format!("{}.made", b.out.display())).unwrap();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&made.permissions()) & 0o777,
        0o660
    );
}

/// [GX-27] A container with volumes gives the shim their groups. The
/// command starts only when the process has these and no other; its own is
/// no matter. Mutations caught: the groups not compared; one too many let
/// through.
#[test]
fn the_command_starts_only_with_the_groups_of_the_volumes() {
    let own = rustix::process::getgid().as_raw();
    let mut has: Vec<u32> = rustix::process::getgroups()
        .unwrap()
        .iter()
        .map(|g| g.as_raw())
        .filter(|g| *g != own)
        .collect();
    has.push(own);
    let list = |groups: &[u32]| {
        let groups: Vec<String> = groups.iter().map(u32::to_string).collect();
        groups.join(",")
    };
    let try_with = |groups: &str| {
        let run = Run::new(&[]);
        let ended = run
            .command(&["--groups", groups], &["/bin/sh", "-c", "echo ran > $OUT"])
            .output()
            .unwrap();
        (ended.status.code(), run.out(), run)
    };
    let (status, out, _) = try_with(&list(&has));
    assert_eq!((status, out.as_str()), (Some(0), "ran\n"));

    has.push(4_000_000_001);
    let (status, out, run) = try_with(&list(&has));
    assert_eq!((status, out.as_str()), (Some(126), ""));
    assert!(
        run.log().contains("not those of its volumes"),
        "{}",
        run.log()
    );
    assert_eq!(run.record().failed, Some(exit::Failure::Start));
    assert!(!run.run.join("env").exists(), "the variables are gone");
}

/// [GX-27] The user and the group of the plan are compared too. Mutation
/// caught: one of them not compared.
#[test]
fn the_command_starts_only_as_the_user_of_the_plan() {
    let (uid, gid) = (
        rustix::process::getuid().as_raw(),
        rustix::process::getgid().as_raw(),
    );
    for (ids, starts) in [
        ((uid, gid), true),
        ((uid + 1, gid), false),
        ((uid, gid + 1), false),
    ] {
        let run = Run::new(&[]);
        let ended = run
            .command(
                &["--as", &format!("{}:{}", ids.0, ids.1)],
                &["/bin/sh", "-c", "echo ran > $OUT"],
            )
            .output()
            .unwrap();
        assert_eq!(ended.status.code(), Some(if starts { 0 } else { 126 }));
        assert_eq!(run.out() == "ran\n", starts, "{ids:?}");
        assert!(
            starts || run.log().contains("not the user"),
            "{}",
            run.log()
        );
    }
}

#[test]
fn the_status_is_passed_on_and_written_in_the_exit_record() {
    let b = Run::new(&[]);
    let output = b.sh("echo to the log; echo error too >&2; exit 3");
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(b.log(), "to the log\nerror too\n");
    let record = b.record();
    assert_eq!(
        (record.status, record.signal, record.deadline),
        (Some(3), None, false)
    );

    let b = Run::new(&[]);
    let output = b.sh("kill -9 $$");
    assert_eq!(output.status.code(), Some(128 + 9));
    let record = b.record();
    assert_eq!((record.status, record.signal), (None, Some(9)));

    let b = Run::new(&[]);
    let output = b.command(&[], &["/no/such/program"]).output().unwrap();
    assert_eq!(output.status.code(), Some(127));
    assert_eq!(b.record().status, Some(127));
}

#[test]
fn the_deadline_ends_the_workload_with_deadline_true() {
    let b = Run::new(&[]);
    let started = Instant::now();
    let output = b
        .command(&["--deadline", "1"], &["sleep", "60"])
        .output()
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(output.status.code(), Some(128 + 15));
    let record = b.record();
    assert!(record.deadline);
    assert_eq!(record.signal, Some(15));
    assert!(b.log().contains("deadline"), "{}", b.log());
}

#[test]
fn the_deadlines_term_reaches_a_grandchild() {
    // The variables reach the command only through the file.
    let inner = r#"trap 'echo term > "$OUT"; exit 0' TERM; while :; do sleep 0.1; done"#;
    let b = Run::new(&[("INNER", inner)]);
    // The leader waits for the grandchild after the TERM, since the rest of
    // the group is killed once the leader ends.
    let leader = r#"/bin/sh -c "$INNER" & child=$!; trap 'wait $child; exit 3' TERM; wait $child"#;
    let output = b
        .command(&["--deadline", "1"], &["/bin/sh", "-c", leader])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(b.out().trim(), "term", "{}", b.log());
    assert!(b.record().deadline);
}

#[test]
fn the_rest_of_the_group_is_ended_and_reaped_when_the_workload_ends() {
    let b = Run::new(&[]);
    let started = Instant::now();
    let output = b.sh(r#"sleep 60 & echo $! > "$OUT"; sleep 60 & exit 0"#);
    assert!(output.status.success(), "{output:?}");
    assert!(started.elapsed() < Duration::from_secs(20));
    let pid: i32 = b.out().trim().parse().unwrap();
    assert!(!alive(pid), "a process of the workload's group outlived it");
    // Reaped by the shim: not even a zombie is left under its parent.
    assert!(!Path::new(&format!("/proc/{pid}")).exists());
}

/// Waits until `path` holds a line, for at most 10 s.
fn wait_for_line(path: &Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if text.ends_with('\n') || Instant::now() > deadline {
            return text;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The signals blocked of process `pid`, from `/proc/<pid>/status`.
fn blocked(pid: u32) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix("SigBlk:"))
        .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        .unwrap_or(0)
}

/// Whether TERM (15) is in a mask of `/proc/<pid>/status`.
fn has_term(mask: u64) -> bool {
    mask & (1 << (15 - 1)) != 0
}

fn term(pid: u32) {
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap(),
        rustix::process::Signal::TERM,
    )
    .unwrap();
}

/// A grandchild that writes `term` to `$OUT` when TERM reaches it; its
/// parent, the command, waits for it and then ends with 3. The command
/// writes the grandchild's pid to `$READY` once both have their traps.
const TRAPPED: &str =
    r#"trap 'echo term > "$OUT"; exit 0' TERM; echo $$ > "$READY"; while :; do sleep 0.1; done"#;
const LEADER: &str =
    r#"trap 'wait $child; exit 3' TERM; /bin/sh -c "$TRAPPED" & child=$!; wait $child"#;

#[test]
fn term_reaches_the_whole_group() {
    let ready = tempfile::NamedTempFile::new().unwrap();
    let ready_path = ready.path().display().to_string();
    let b = Run::new(&[("TRAPPED", TRAPPED), ("READY", &ready_path)]);
    let mut child = b.command(&[], &["/bin/sh", "-c", LEADER]).spawn().unwrap();
    let grandchild: i32 = wait_for_line(ready.path()).trim().parse().unwrap();
    term(child.id());
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(3), "{}", b.log());
    assert_eq!(b.out().trim(), "term", "{}", b.log());
    assert!(!alive(grandchild));
    let record = b.record();
    assert_eq!((record.status, record.signal), (Some(3), None));
    assert!(!record.deadline);
}

#[test]
fn a_term_to_the_shim_ends_the_command_and_the_record_says_so() {
    let b = Run::new(&[]);
    let mut child = b
        .command(
            &[],
            &["/bin/sh", "-c", r#"echo $$ > "$OUT"; exec sleep 60"#],
        )
        .spawn()
        .unwrap();
    wait_for_line(&b.out);
    let started = Instant::now();
    term(child.id());
    let status = child.wait().unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(status.code(), Some(128 + 15), "{}", b.log());
    let record = b.record();
    assert_eq!((record.status, record.signal), (None, Some(15)));
    assert!(!record.deadline);
}

#[test]
fn a_command_that_ignores_term_is_ended_by_the_deadline_as_before() {
    let b = Run::new(&[]);
    let started = Instant::now();
    let mut child = b
        .command(
            &["--deadline", "1"],
            &[
                "/bin/sh",
                "-c",
                r#"trap '' TERM; echo ready > "$OUT"; while :; do sleep 0.1; done"#,
            ],
        )
        .spawn()
        .unwrap();
    wait_for_line(&b.out);
    // Passed on and ignored.
    term(child.id());
    let status = child.wait().unwrap();
    let took = started.elapsed();
    assert!(took >= Duration::from_secs(5), "{took:?}");
    assert!(took < Duration::from_secs(30), "{took:?}");
    assert_eq!(status.code(), Some(128 + 9), "{}", b.log());
    let record = b.record();
    assert_eq!(record.signal, Some(9));
    assert!(record.deadline);
}

#[test]
fn a_signal_that_comes_before_the_command_starts_is_not_lost() {
    // The shim is stopped as soon as it has blocked TERM; while it is
    // stopped and has no child, TERM is sent. Tried until that moment is
    // caught before the command has started.
    for _ in 0..50 {
        let b = Run::new(&[]);
        let mut child = b.command(&[], &["sleep", "60"]).spawn().unwrap();
        let pid = child.id();
        let raw = rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap();
        while !has_term(blocked(pid)) {
            std::hint::spin_loop();
        }
        rustix::process::kill_process(raw, rustix::process::Signal::STOP).unwrap();
        // Stopped once its state says so.
        while !std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .unwrap_or_default()
            .rsplit(')')
            .next()
            .unwrap_or("")
            .trim_start()
            .starts_with('T')
        {
            std::thread::sleep(Duration::from_millis(1));
        }
        let children: String = std::fs::read_dir(format!("/proc/{pid}/task"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|t| std::fs::read_to_string(t.path().join("children")).unwrap_or_default())
            .collect();
        let before = children.trim().is_empty();
        let started = Instant::now();
        term(pid);
        rustix::process::kill_process(raw, rustix::process::Signal::CONT).unwrap();
        let status = child.wait().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the TERM was lost"
        );
        assert_eq!(status.code(), Some(128 + 15), "{}", b.log());
        assert_eq!(b.record().signal, Some(15));
        if before {
            return;
        }
    }
    panic!("the command had always started before the shim could be stopped");
}

#[test]
fn signals_after_the_command_ended_do_nothing_wrong() {
    // The command ignores TERM and ends with 7 by itself; TERM is sent to
    // the shim again and again until the shim has ended.
    let b = Run::new(&[]);
    let mut child = b
        .command(
            &[],
            &[
                "/bin/sh",
                "-c",
                r#"trap '' TERM; echo ready > "$OUT"; sleep 0.3; exit 7"#,
            ],
        )
        .spawn()
        .unwrap();
    wait_for_line(&b.out);
    let pid = rustix::process::Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        std::thread::sleep(Duration::from_millis(2));
    };
    assert_eq!(status.code(), Some(7), "{}", b.log());
    let record = b.record();
    assert_eq!((record.status, record.signal), (Some(7), None));
}

/// The line `SigBlk:` of a log, as a mask.
fn sig_blk(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix("SigBlk:"))
        .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
}

#[test]
fn the_command_starts_with_no_signal_blocked() {
    // `grep` itself, not a shell: `dash` empties its mask when it starts,
    // and would hide a mask the shim left blocked.
    let grep = ["grep", "^SigBlk:", "/proc/self/status"];
    let b = Run::new(&[]);
    let output = b.command(&[], &grep).output().unwrap();
    assert!(output.status.success(), "exec: {output:?} {}", b.log());
    assert_eq!(sig_blk(&b.log()), Some(0), "exec: {}", b.log());

    let b = Run::new(&[]);
    let socket = b.run.join("proxy.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let output = Command::new(&*SHIM)
        .args(["relay", "--socket"])
        .arg(&socket)
        .args(["--port", &port.to_string(), "--log"])
        .arg(&b.log)
        .arg("--env")
        .arg(b.run.join("env"))
        .arg("--")
        .args(grep)
        .output()
        .unwrap();
    assert!(output.status.success(), "relay: {output:?} {}", b.log());
    assert_eq!(sig_blk(&b.log()), Some(0), "relay: {}", b.log());

    // `selftest` runs `<tool> --version`: here a Perl script (perl-base is
    // part of every Debian and Ubuntu installation) that writes its mask.
    let perl = Path::new("/usr/bin/perl");
    if !perl.exists() {
        eprintln!(
            "skipped: the part of the_command_starts_with_no_signal_blocked for `selftest` needs /usr/bin/perl"
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("mask");
    let tool = dir.path().join("tool");
    std::fs::write(
        &tool,
        format!(
            "#!/usr/bin/perl\nopen(my $in, '<', '/proc/self/status') or die;\n\
             open(my $out, '>', '{}') or die;\nprint $out grep {{ /^SigBlk:/ }} <$in>;\n",
            out.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let output = Command::new(&*SHIM)
        .args(["selftest", "--tool"])
        .arg(&tool)
        .output()
        .unwrap();
    assert!(output.status.success(), "selftest: {output:?}");
    let written = std::fs::read_to_string(&out).unwrap_or_default();
    assert_eq!(
        sig_blk(&written),
        Some(0),
        "selftest: {written:?} {output:?}"
    );
}

#[test]
fn the_command_gets_no_descriptor_the_shim_inherited() {
    // Descriptor 50, not close-on-exec, is open in the shim's parent.
    let file = tempfile::tempfile().unwrap();
    let high = rustix::io::fcntl_dupfd_cloexec(&file, 50).unwrap();
    rustix::io::fcntl_setfd(&high, rustix::io::FdFlags::empty()).unwrap();
    let number = std::os::fd::AsRawFd::as_raw_fd(&high);
    // `ls` lists its own descriptor of the directory too: the lowest free
    // number, 3.
    let list = r#"ls /proc/self/fd > "$OUT""#;
    // Without the shim, the command would get it.
    let direct = Command::new("/bin/sh")
        .args(["-c", &list.replace("\"$OUT\"", "/dev/stdout")])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&direct.stdout)
            .split_whitespace()
            .any(|n| n == number.to_string()),
        "{direct:?}"
    );
    let b = Run::new(&[]);
    let output = b.sh(list);
    assert!(output.status.success(), "{output:?}");
    let seen: Vec<String> = b.out().split_whitespace().map(str::to_owned).collect();
    assert_eq!(seen, ["0", "1", "2", "3"], "{}", b.log());
    drop(high);
}

/// The shim as the first process of a new pid namespace, as in a
/// container: a TERM from outside reaches the command. Needs root and
/// `unshare`; skipped by name where the namespace cannot be made, unless
/// `OPENSEAT_TEST_AS_ROOT` is set.
#[test]
fn as_the_first_process_of_a_pid_namespace_term_reaches_the_command() {
    let can = rustix::process::geteuid().is_root()
        && Command::new("unshare")
            .args(["--pid", "--fork", "--mount-proc", "true"])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
    if !can {
        assert!(
            std::env::var_os("OPENSEAT_TEST_AS_ROOT").is_none(),
            "a pid namespace cannot be made here and OPENSEAT_TEST_AS_ROOT is set"
        );
        eprintln!(
            "skipped: as_the_first_process_of_a_pid_namespace_term_reaches_the_command \
             needs root and `unshare --pid`"
        );
        return;
    }
    let ready = tempfile::NamedTempFile::new().unwrap();
    let ready_path = ready.path().display().to_string();
    let b = Run::new(&[("TRAPPED", TRAPPED), ("READY", &ready_path)]);
    let shim = b.command(&[], &["/bin/sh", "-c", LEADER]);
    let mut outer = Command::new("unshare");
    outer
        .args(["--pid", "--fork", "--mount-proc", "--"])
        .arg(shim.get_program())
        .args(shim.get_args())
        .env_clear()
        .env("PATH", "/usr/bin:/bin");
    let mut unshare = outer.spawn().unwrap();
    wait_for_line(ready.path());
    // The shim, seen from here: the child of `unshare`.
    let children =
        std::fs::read_to_string(format!("/proc/{0}/task/{0}/children", unshare.id())).unwrap();
    let shim_pid: u32 = children.split_whitespace().next().unwrap().parse().unwrap();
    let ns_pid = std::fs::read_to_string(format!("/proc/{shim_pid}/status"))
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("NSpid:").map(str::to_owned))
        .unwrap();
    assert_eq!(ns_pid.split_whitespace().last(), Some("1"), "{ns_pid}");
    let started = Instant::now();
    term(shim_pid);
    let status = unshare.wait().unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(status.code(), Some(3), "{}", b.log());
    assert_eq!(b.out().trim(), "term", "{}", b.log());
    assert_eq!(b.record().status, Some(3));
}

#[test]
fn a_planted_environment_file_or_exit_record_is_not_followed() {
    let dir = tempfile::tempdir().unwrap();
    let canary = dir.path().join("canary");
    std::fs::write(&canary, b"SECRET=from the canary\0").unwrap();
    let b = Run::new(&[]);
    // The environment file is a link: refused, and the target kept.
    std::fs::remove_file(b.run.join("env")).unwrap();
    std::os::unix::fs::symlink(&canary, b.run.join("env")).unwrap();
    let output = b.sh(r#"echo ran > "$OUT""#);
    assert_eq!(output.status.code(), Some(126));
    assert_eq!(b.out(), "");
    assert!(b.log().contains("is a link"), "{}", b.log());
    assert_eq!(std::fs::read(&canary).unwrap(), b"SECRET=from the canary\0");

    // A link left at the exit record's name is replaced, not followed.
    let b = Run::new(&[]);
    std::os::unix::fs::symlink(&canary, b.run.join("exit")).unwrap();
    let output = b.sh("exit 4");
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(std::fs::read(&canary).unwrap(), b"SECRET=from the canary\0");
    assert!(
        std::fs::symlink_metadata(b.run.join("exit"))
            .unwrap()
            .is_file()
    );
    assert_eq!(b.record().status, Some(4));

    // So is one the workload makes while it runs.
    let b = Run::new(&[]);
    let script = format!(
        r#"rm -f "$ENVFILE.x"; ln -s {} "$(dirname "$ENVFILE")/exit"; exit 5"#,
        canary.display()
    );
    let output = b.sh(&script);
    assert_eq!(output.status.code(), Some(5));
    assert_eq!(std::fs::read(&canary).unwrap(), b"SECRET=from the canary\0");
    assert_eq!(b.record().status, Some(5));
}

#[test]
fn a_missing_log_or_bad_arguments_end_the_shim_before_anything_runs() {
    let b = Run::new(&[]);
    std::fs::remove_file(&b.log).unwrap();
    let output = b.sh(r#"echo ran > "$OUT""#);
    assert_eq!(output.status.code(), Some(126));
    assert_eq!(b.out(), "");
    // The environment file, with its secrets, is gone all the same, and the
    // record says what failed.
    assert!(!b.run.join("env").exists());
    let record = b.record();
    assert_eq!(
        (record.status, record.failed),
        (Some(126), Some(exit::Failure::Log))
    );
    // An environment file that cannot be used: the record says so.
    let b = Run::new(&[]);
    std::fs::write(b.run.join("env"), b"NO_EQUALS\0").unwrap();
    let output = b.sh(r#"echo ran > "$OUT""#);
    assert_eq!(output.status.code(), Some(126));
    assert_eq!(b.out(), "");
    assert!(!b.run.join("env").exists());
    assert_eq!(b.record().failed, Some(exit::Failure::Env));
    for args in [
        &[][..],
        &["exec"],
        &["exec", "--log", "/x", "--", "true"],
        &["bogus"],
        &["maint"],
        &["maint", "mkdir", "/x"],
        &["probe"],
        &["probe", "alloc", "-1"],
        &["probe", "memory", "-1"],
        &["selftest", "--interpreter"],
        &["relay", "--port", "3128", "--", "true"],
    ] {
        let output = Command::new(&*SHIM).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(
            !String::from_utf8_lossy(&output.stderr).contains("panicked"),
            "{args:?}"
        );
    }
}

// --------------------------------------------------------- read_claims (C94)

#[test]
fn read_claims_refuses_a_link_a_fifo_another_owner_and_a_large_file() {
    let dir = tempfile::tempdir().unwrap();
    let fd = dir_fd(dir.path());
    let me = rustix::process::geteuid().as_raw();
    std::fs::write(
        dir.path().join("good"),
        "status=0\noom_kills=1\ndeadline=false\n",
    )
    .unwrap();
    let good = exit::read_claims(fd.as_fd(), "good", me).unwrap();
    assert_eq!((good.status, good.oom_kills), (Some(0), 1));

    std::os::unix::fs::symlink("good", dir.path().join("link")).unwrap();
    let e = exit::read_claims(fd.as_fd(), "link", me).unwrap_err();
    assert!(e.to_string().contains("link"), "{e}");

    rustix::fs::mknodat(
        &fd,
        "fifo",
        FileType::Fifo,
        Mode::from_bits_truncate(0o644),
        0,
    )
    .unwrap();
    let started = Instant::now();
    let e = exit::read_claims(fd.as_fd(), "fifo", me).unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "it waited on the pipe"
    );
    assert!(e.to_string().contains("not a regular file"), "{e}");

    let e = exit::read_claims(fd.as_fd(), "good", me.wrapping_add(1)).unwrap_err();
    assert!(e.to_string().contains("belongs to user"), "{e}");

    std::fs::write(dir.path().join("large"), "deadline=false\n".repeat(300)).unwrap();
    let e = exit::read_claims(fd.as_fd(), "large", me).unwrap_err();
    assert!(e.to_string().contains("larger than 4096"), "{e}");

    std::fs::create_dir(dir.path().join("dir")).unwrap();
    assert!(exit::read_claims(fd.as_fd(), "dir", me).is_err());
    assert!(exit::read_claims(fd.as_fd(), "../good", me).is_err());

    // A record with a second name (C120(6)): no claim, under either name.
    std::fs::hard_link(dir.path().join("good"), dir.path().join("second")).unwrap();
    for name in ["good", "second"] {
        let e = exit::read_claims(fd.as_fd(), name, me).unwrap_err();
        assert!(e.to_string().contains("2 names"), "{name}: {e}");
    }
}

// ------------------------------------------------------------------- relay

#[test]
fn relay_carries_the_workloads_connections_to_the_proxy_socket() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("proxy");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    // The proxy says when a connection reached it; the workload waits for
    // that, so that the relay is not ended with it before it carried one.
    let reached = dir.path().join("reached");
    let served = {
        let reached = reached.clone();
        std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            conn.write_all(b"hello from the proxy").unwrap();
            std::fs::write(&reached, b"").unwrap();
        })
    };
    let log = dir.path().join("log");
    std::fs::write(&log, b"").unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let address = format!("127.0.0.1:{port}");
    let output = Command::new(&*SHIM)
        .args(["relay", "--socket"])
        .arg(&socket)
        .args(["--port", &port.to_string(), "--log"])
        .arg(&log)
        .args(["--", "/bin/sh", "-c"])
        .arg(format!(
            "{} probe net {address}; n=0; while [ ! -e {} ] && [ $n -lt 200 ]; do sleep 0.05; n=$((n+1)); done; test -e {}",
            *SHIM,
            reached.display(),
            reached.display()
        ))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    served.join().unwrap();
    let printed = std::fs::read_to_string(&log).unwrap();
    assert!(printed.contains(r#""ok":true"#), "{printed}");

    // A command that ends with a status of the steps' range does not pass
    // for a failed step (`openseat_shim::relay::ended_with`).
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let output = Command::new(&*SHIM)
        .args(["relay", "--socket"])
        .arg(&socket)
        .args(["--port", &port.to_string(), "--log"])
        .arg(&log)
        .args(["--", "/bin/sh", "-c", "exit 91"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
}

/// [C138(1)] A build's log is a Unix socket the Hub listens on: the
/// shim connects to it and the command's output and the shim's own lines
/// go there, so that no file of the Hub's is writable in a build. An
/// environment file in a directory of the build's own is read and
/// removed as in a runtime directory.
#[test]
fn relay_writes_its_log_to_a_socket_the_hub_listens_on() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("l");
    let listener = std::os::unix::net::UnixListener::bind(&log).unwrap();
    let read = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut text = String::new();
        conn.read_to_string(&mut text).unwrap();
        text
    });
    let scratch = dir.path().join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    let vars = BTreeMap::from([("STEP_SAYS".to_owned(), "from the step".to_owned())]);
    envfile::write(dir_fd(&scratch).as_fd(), "env-0", &vars, 0o600).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let output = Command::new(&*SHIM)
        .args(["relay", "--socket"])
        .arg(dir.path().join("no-proxy"))
        .args(["--port", &port.to_string(), "--log"])
        .arg(&log)
        .arg("--env")
        .arg(scratch.join("env-0"))
        .args([
            "--",
            "/bin/sh",
            "-c",
            "echo \"$STEP_SAYS\"; echo to-error >&2",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = read.join().unwrap();
    assert!(text.contains("from the step"), "{text}");
    assert!(text.contains("to-error"), "{text}");
    assert!(!scratch.join("env-0").exists());
    // Nothing listens: the shim says so and runs nothing.
    let gone = dir.path().join("gone");
    let _ = std::os::unix::net::UnixListener::bind(&gone).unwrap();
    let ran = dir.path().join("ran");
    let output = Command::new(&*SHIM)
        .args(["relay", "--socket"])
        .arg(dir.path().join("no-proxy"))
        .args(["--port", &port.to_string(), "--log"])
        .arg(&gone)
        .args(["--", "/bin/sh", "-c"])
        .arg(format!("touch {}", ran.display()))
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(!ran.exists());
}

/// A run's log socket goes away while the run writes (the Hub stopped,
/// C136(2)): the workload writes on and ends as it would, what came
/// while nothing listened is counted, and a socket bound again at the same
/// path gets the rest, after a line that says what was lost.
#[test]
fn a_log_socket_that_goes_away_does_not_end_the_workload() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("l");
    let listener = std::os::unix::net::UnixListener::bind(&log).unwrap();
    let scratch = dir.path().join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    envfile::write(dir_fd(&scratch).as_fd(), "env", &BTreeMap::new(), 0o600).unwrap();
    let child = Command::new(&*SHIM)
        .args(["exec", "--env"])
        .arg(scratch.join("env"))
        .arg("--log")
        .arg(&log)
        .args([
            "--",
            "/bin/sh",
            "-c",
            "echo one; sleep 1; echo two; sleep 2; echo three",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // The first Hub reads the first line and goes away.
    let (mut conn, _) = listener.accept().unwrap();
    let mut first = [0u8; 4];
    conn.read_exact(&mut first).unwrap();
    assert_eq!(&first, b"one\n");
    drop(conn);
    drop(listener);
    std::fs::remove_file(&log).unwrap();
    // The next Hub listens at the same path once `two` was written.
    std::thread::sleep(Duration::from_millis(1800));
    let listener = std::os::unix::net::UnixListener::bind(&log).unwrap();
    listener.set_nonblocking(true).unwrap();
    let waited = Instant::now();
    let mut conn = loop {
        match listener.accept() {
            Ok((conn, _)) => break conn,
            Err(_) if waited.elapsed() < Duration::from_secs(15) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                let output = child.wait_with_output().unwrap();
                panic!("the shim did not connect again: {e}; {output:?}");
            }
        }
    };
    conn.set_nonblocking(false).unwrap();
    conn.set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let mut text = String::new();
    conn.read_to_string(&mut text).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?} {text}");
    assert!(
        text.contains("4 bytes of the log were lost while nothing listened"),
        "{text}"
    );
    assert!(text.contains("three"), "{text}");
    assert!(!text.contains("two"), "{text}");
}

/// C139, DH5: a Hub that is frozen (it listens and reads nothing) holds
/// the workload's writes to its log no longer than the shim's write
/// timeout: the connection is dropped, what comes is counted as lost,
/// and the workload ends as it would. Mutation caught: no write timeout
/// (the workload waits on its write until its time limit).
#[test]
fn a_frozen_hub_does_not_hold_the_workload() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("l");
    let listener = std::os::unix::net::UnixListener::bind(&log).unwrap();
    let scratch = dir.path().join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    envfile::write(dir_fd(&scratch).as_fd(), "env", &BTreeMap::new(), 0o600).unwrap();
    let began = Instant::now();
    let mut child = Command::new(&*SHIM)
        .args(["exec", "--env"])
        .arg(scratch.join("env"))
        .arg("--log")
        .arg(&log)
        .args([
            "--",
            "/bin/sh",
            "-c",
            "head -c 8000000 /dev/zero; echo done",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Accepted and never read: the socket's buffer fills.
    let (held, _) = listener.accept().unwrap();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if began.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            panic!("the workload was held by a Hub that reads nothing");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(status.code(), Some(0));
    drop(held);
}

/// A run whose log is a socket ends when its workload ends: the shim
/// holds no end of the log's pipe of its own past the workload's start,
/// so its copy reads the pipe's end at once, not at the shim's bound for
/// the copy (`FORWARD_END`, 10 s). On real Podman, a run of 2 s past its
/// time limit read as ended after 12 s. Mutation caught: the spawned
/// command (which holds the ends it gave the child) kept to the shim's
/// end.
#[test]
fn a_run_with_a_log_socket_ends_with_its_workload() {
    for (args, code, said) in [
        (&["--", "/bin/sh", "-c", "echo hi"][..], 0, "hi"),
        (
            &[
                "--deadline",
                "1",
                "--",
                "/bin/sh",
                "-c",
                "echo started; sleep 300",
            ][..],
            143,
            "ended at its deadline",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("l");
        let listener = std::os::unix::net::UnixListener::bind(&log).unwrap();
        let served = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut text = String::new();
            conn.read_to_string(&mut text).unwrap();
            text
        });
        let scratch = dir.path().join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        envfile::write(dir_fd(&scratch).as_fd(), "env", &BTreeMap::new(), 0o600).unwrap();
        let began = Instant::now();
        let output = Command::new(&*SHIM)
            .args(["exec", "--env"])
            .arg(scratch.join("env"))
            .arg("--log")
            .arg(&log)
            .args(args)
            .output()
            .unwrap();
        let took = began.elapsed();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        // The deadline's second, and room for a slow host; far from the
        // copy's own bound of 10 s.
        assert!(took < Duration::from_secs(5), "{args:?} took {took:?}");
        let text = served.join().unwrap();
        assert!(text.contains(said), "{text}");
    }
}

// ------------------------------------------------------------------- maint

fn maint(args: &[&Path]) -> Output {
    Command::new(&*SHIM)
        .arg("maint")
        .args(args)
        .output()
        .unwrap()
}

fn s(text: &str) -> &Path {
    Path::new(text)
}

#[test]
fn maint_packs_unpacks_empties_makes_and_removes() {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    std::fs::create_dir_all(tree.join("a")).unwrap();
    std::fs::write(tree.join("a/f"), b"content").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", tree.join("a/l")).unwrap();
    assert_eq!(maint(&[s("empty"), &tree]).status.code(), Some(1));
    let archive = dir.path().join("archive");
    let packed = maint(&[s("pack"), &tree, &archive]);
    assert!(packed.status.success(), "{packed:?}");
    let into = dir.path().join("into");
    std::fs::create_dir(&into).unwrap();
    assert_eq!(maint(&[s("empty"), &into]).status.code(), Some(0));
    let me = rustix::process::geteuid().as_raw().to_string();
    let gid = rustix::process::getegid().as_raw().to_string();
    let unpacked = maint(&[s("unpack"), &archive, &into, s(&me), s(&gid)]);
    assert!(unpacked.status.success(), "{unpacked:?}");
    assert_eq!(std::fs::read(into.join("a/f")).unwrap(), b"content");
    assert_eq!(
        std::fs::read_link(into.join("a/l")).unwrap(),
        Path::new("/etc/passwd")
    );
    // Unpacking again into that tree, which is not empty, is refused.
    let again = maint(&[s("unpack"), &archive, &into, s(&me), s(&gid)]);
    assert_eq!(again.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&again.stderr).contains("is not empty"),
        "{again:?}"
    );
    // Limits are passed on.
    let small = dir.path().join("small");
    let refused = Command::new(&*SHIM)
        .args(["maint", "pack"])
        .args([&tree, &small])
        .args(["--max-entries", "1"])
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1));
    assert!(!small.exists(), "a refused archive is removed");

    let made = dir.path().join("made");
    let mkdir = maint(&[s("mkdir"), &made, s(&me), s(&gid), s("0750")]);
    assert!(mkdir.status.success(), "{mkdir:?}");
    let mode =
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&made).unwrap().permissions());
    assert_eq!(mode & 0o7777, 0o750);
    assert_eq!(
        maint(&[
            s("mkdir"),
            &dir.path().join("x"),
            s(&me),
            s(&gid),
            s("4755")
        ])
        .status
        .code(),
        Some(1)
    );

    let removed = maint(&[s("remove"), dir.path(), s("tree")]);
    assert!(removed.status.success(), "{removed:?}");
    assert!(!tree.exists());
    assert!(Path::new("/etc/passwd").exists());
}

/// [C120(6)] `check-dir` says whether a directory has exactly the owner
/// and mode asked; a `mkdir` that cannot give them leaves no directory.
#[test]
fn maint_measure_counts_a_tree_and_names_what_it_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    std::fs::create_dir_all(tree.join("a/empty")).unwrap();
    std::fs::write(tree.join("a/f"), b"content").unwrap();
    std::fs::write(tree.join("g"), vec![7u8; 1000]).unwrap();
    std::os::unix::fs::symlink("/etc/passwd", tree.join("a/l")).unwrap();
    let op = dir.path().join("op");
    std::fs::create_dir(&op).unwrap();
    let answer = op.join("size");
    let measured = maint(&[s("measure"), &tree, &answer]);
    assert!(measured.status.success(), "{measured:?}");
    // 7 + 1000 bytes; a, a/empty, a/f, a/l and g.
    assert_eq!(std::fs::read_to_string(&answer).unwrap(), "1007 5\n");
    // Nothing of the tree changed, and an answer already there is not
    // written over.
    assert_eq!(std::fs::read(tree.join("a/f")).unwrap(), b"content");
    let again = maint(&[s("measure"), &tree, &answer]);
    assert_eq!(again.status.code(), Some(6), "{again:?}");
    assert_eq!(std::fs::read_to_string(&answer).unwrap(), "1007 5\n");
    // A tree the archive refuses is answered 1, its refusal named beside
    // the answer, as `pack` writes it.
    std::fs::hard_link(tree.join("g"), tree.join("a/second")).unwrap();
    let op2 = dir.path().join("op2");
    std::fs::create_dir(&op2).unwrap();
    let refused = maint(&[s("measure"), &tree, &op2.join("size")]);
    assert_eq!(refused.status.code(), Some(1), "{refused:?}");
    assert!(!op2.join("size").exists());
    let refusal = std::fs::read_to_string(op2.join("refusal")).unwrap();
    assert!(refusal.starts_with("content: "), "{refusal}");
    assert!(
        refusal.contains("second") || refusal.contains("`g`"),
        "{refusal}"
    );
    // A limit is a refusal of its own kind.
    let op3 = dir.path().join("op3");
    std::fs::create_dir(&op3).unwrap();
    std::fs::remove_file(tree.join("a/second")).unwrap();
    let limited = Command::new(&*SHIM)
        .args(["maint", "measure"])
        .args([&tree, &op3.join("size")])
        .args(["--max-bytes", "10"])
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(1), "{limited:?}");
    let refusal = std::fs::read_to_string(op3.join("refusal")).unwrap();
    assert!(refusal.starts_with("limit: "), "{refusal}");
    assert_eq!(maint(&[s("measure"), &tree]).status.code(), Some(2));
}

#[test]
fn maint_check_dir_and_a_failed_mkdir_leaves_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let me = rustix::process::geteuid().as_raw();
    let gid = rustix::process::getegid().as_raw();
    let (me_s, gid_s) = (me.to_string(), gid.to_string());
    let made = dir.path().join("made");
    let mkdir = maint(&[s("mkdir"), &made, s(&me_s), s(&gid_s), s("0700")]);
    assert!(mkdir.status.success(), "{mkdir:?}");
    let check = |path: &Path, uid: &str, gid: &str, mode: &str| {
        maint(&[s("check-dir"), path, s(uid), s(gid), s(mode)])
    };
    assert_eq!(check(&made, &me_s, &gid_s, "0700").status.code(), Some(0));
    // [C127(3)] Another owner, a link, or not a directory: something else
    // is there (4); the owner's directory with another mode: 5.
    let other = (me + 1).to_string();
    let wrong = check(&made, &other, &gid_s, "0700");
    assert_eq!(wrong.status.code(), Some(4));
    assert!(
        String::from_utf8_lossy(&wrong.stderr).contains(&format!("not {other}:")),
        "{wrong:?}"
    );
    let mode = check(&made, &me_s, &gid_s, "0750");
    assert_eq!(mode.status.code(), Some(5), "{mode:?}");
    std::os::unix::fs::symlink(&made, dir.path().join("link")).unwrap();
    assert_eq!(
        check(&dir.path().join("link"), &me_s, &gid_s, "0700")
            .status
            .code(),
        Some(4)
    );
    std::fs::write(dir.path().join("file"), b"").unwrap();
    assert_eq!(
        check(&dir.path().join("file"), &me_s, &gid_s, "0700")
            .status
            .code(),
        Some(4)
    );
    // A check that cannot look is a failure (1), never "something else".
    assert_eq!(
        check(&dir.path().join("absent/below"), &me_s, &gid_s, "0700")
            .status
            .code(),
        Some(1)
    );
    // [C122(7)] Nothing there is its own answer, 3: the Hub tells a tree
    // that is gone from one that is another id's.
    let absent = check(&dir.path().join("absent"), &me_s, &gid_s, "0700");
    assert_eq!(absent.status.code(), Some(3), "{absent:?}");
    assert!(
        String::from_utf8_lossy(&absent.stderr).contains("there is nothing at"),
        "{absent:?}"
    );
    assert_eq!(check(&made, "x", &gid_s, "0700").status.code(), Some(1));

    // A `mkdir` whose `chown` fails: as a user who may not give a
    // directory away (the test's own user, or, under root, `nobody`).
    let open = dir.path().join("open");
    std::fs::create_dir(&open).unwrap();
    std::fs::set_permissions(dir.path(), PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&open, PermissionsExt::from_mode(0o777)).unwrap();
    let target = open.join("d");
    let mut command = Command::new(&*SHIM);
    command.arg("maint").arg("mkdir").arg(&target);
    if me == 0 {
        use std::os::unix::process::CommandExt;
        command.uid(65534).gid(65534).args(["0", "0", "0700"]);
    } else {
        command.args([&other, &gid_s, "0700"]);
    }
    let failed = command.output().unwrap();
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("it was removed"),
        "{failed:?}"
    );
    assert!(!target.exists(), "no directory of the wrong owner is left");

    // [C127(3)] `mkdir` of a directory already there: the owner's is taken
    // and given its mode again (its workload changed it); another owner's
    // is something else (4), and left as it is.
    std::fs::set_permissions(&made, PermissionsExt::from_mode(0o755)).unwrap();
    let again = maint(&[s("mkdir"), &made, s(&me_s), s(&gid_s), s("0700")]);
    assert_eq!(again.status.code(), Some(0), "{again:?}");
    let mode = std::fs::metadata(&made).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o700);
    let theirs = maint(&[s("mkdir"), &made, s(&other), s(&gid_s), s("0700")]);
    assert_eq!(theirs.status.code(), Some(4), "{theirs:?}");
    let link = maint(&[
        s("mkdir"),
        &dir.path().join("link"),
        s(&me_s),
        s(&gid_s),
        s("0700"),
    ]);
    assert_eq!(link.status.code(), Some(4), "{link:?}");
}

/// [C127(3), C127(7)] `owns`: a directory of that owner and group whatever
/// its mode, and each named entry in it not there or its own owner's; all
/// of a run's trees in one call.
#[test]
fn maint_owns_checks_owner_and_group_not_mode() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let me = rustix::process::geteuid().as_raw();
    let gid = rustix::process::getegid().as_raw();
    let (me_s, gid_s) = (me.to_string(), gid.to_string());
    let other = (me + 1).to_string();
    let run = dir.path().join("run");
    std::fs::create_dir_all(run.join("work")).unwrap();
    std::fs::set_permissions(&run, PermissionsExt::from_mode(0o555)).unwrap();
    let owns = |path: &Path, rest: &[&str]| {
        let mut args = vec![s("owns"), path, s(&me_s), s(&gid_s)];
        args.extend(rest.iter().map(|r| s(r)));
        maint(&args).status.code()
    };
    assert_eq!(owns(&run, &[]), Some(0));
    assert_eq!(
        owns(&run, &["work", &me_s, &gid_s, "output", &me_s, &gid_s]),
        Some(0),
        "an entry not there is fine"
    );
    assert_eq!(owns(&run, &["work", &other, &gid_s]), Some(4));
    assert_eq!(owns(&dir.path().join("absent"), &[]), Some(3));
    std::os::unix::fs::symlink(&run, dir.path().join("link")).unwrap();
    assert_eq!(owns(&dir.path().join("link"), &[]), Some(4));
    assert_eq!(owns(&run, &["../x", &me_s, &gid_s]), Some(1));
    assert_eq!(
        owns(&run, &["work", &me_s]),
        Some(2),
        "names come in threes"
    );
    std::fs::set_permissions(&run, PermissionsExt::from_mode(0o755)).unwrap();
}

/// [C127(2)] `clear <tree> <uid>` removes nothing unless every entry is
/// that owner's.
#[test]
fn maint_clear_of_an_owner_removes_only_that_owners() {
    let dir = tempfile::tempdir().unwrap();
    let me = rustix::process::geteuid().as_raw();
    let tree = dir.path().join("tree");
    std::fs::create_dir_all(tree.join("d")).unwrap();
    std::fs::write(tree.join("f"), b"x").unwrap();
    let other = (me + 1).to_string();
    let refused = maint(&[s("clear"), &tree, s(&other)]);
    assert_eq!(refused.status.code(), Some(4), "{refused:?}");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("nothing was removed"),
        "{refused:?}"
    );
    assert!(tree.join("f").exists() && tree.join("d").exists());
    let cleared = maint(&[s("clear"), &tree, s(&me.to_string())]);
    assert_eq!(cleared.status.code(), Some(0), "{cleared:?}");
    assert_eq!(std::fs::read_dir(&tree).unwrap().count(), 0);
    assert!(tree.exists());
}

#[test]
fn maint_clear_empties_a_tree_and_leaves_it() {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("kept"), b"kept").unwrap();
    let tree = dir.path().join("tree");
    std::fs::create_dir_all(tree.join("d/e")).unwrap();
    std::fs::write(tree.join("d/e/f"), b"x").unwrap();
    std::fs::write(tree.join("exit"), b"status=0\n").unwrap();
    std::os::unix::fs::symlink(&outside, tree.join("out")).unwrap();
    std::os::unix::fs::symlink(&outside, tree.join("d/out")).unwrap();
    // A directory of another id that no one may enter (mode 0000) is
    // still emptied (C94), as maintenance does with `DAC_OVERRIDE`. Only a
    // test under root can make it another id's and still pass it; as
    // another user the directory stays the test's own, with mode 0700.
    let me = rustix::process::geteuid().as_raw();
    if me == 0 {
        std::os::unix::fs::chown(tree.join("d"), Some(65534), Some(65534)).unwrap();
        std::fs::set_permissions(
            tree.join("d"),
            std::os::unix::fs::PermissionsExt::from_mode(0o000),
        )
        .unwrap();
    } else {
        std::fs::set_permissions(
            tree.join("d"),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
    }
    let cleared = maint(&[s("clear"), &tree]);
    assert!(cleared.status.success(), "{cleared:?}");
    assert!(tree.is_dir());
    assert_eq!(std::fs::read_dir(&tree).unwrap().count(), 0);
    assert_eq!(std::fs::read(outside.join("kept")).unwrap(), b"kept");
    // The tree itself given as a link is refused, and nothing is removed.
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    assert_eq!(maint(&[s("clear"), &link]).status.code(), Some(1));
    assert!(outside.join("kept").exists());
    assert_eq!(maint(&[s("clear")]).status.code(), Some(2));
}

#[test]
fn maint_finish_build_makes_an_environment_read_only_or_removes_it() {
    let dir = tempfile::tempdir().unwrap();
    let env = dir.path().join("env");
    std::fs::create_dir_all(env.join("bin")).unwrap();
    std::fs::write(env.join("bin/python"), b"x").unwrap();
    std::fs::set_permissions(
        env.join("bin/python"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let finished = maint(&[s("finish-build"), &env]);
    assert!(finished.status.success(), "{finished:?}");
    let mode = |p: &Path| {
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(p).unwrap().permissions())
            & 0o7777
    };
    assert_eq!(mode(&env), 0o555);
    assert_eq!(mode(&env.join("bin")), 0o555);

    let bad = dir.path().join("bad");
    std::fs::create_dir(&bad).unwrap();
    std::fs::write(bad.join("su"), b"x").unwrap();
    std::fs::set_permissions(
        bad.join("su"),
        std::os::unix::fs::PermissionsExt::from_mode(0o4755),
    )
    .unwrap();
    let refused = maint(&[s("finish-build"), &bad]);
    assert_eq!(refused.status.code(), Some(1));
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(said.contains("`su`") && said.contains("removed"), "{said}");
    assert!(!bad.exists());
    for p in [env.join("bin"), env.clone()] {
        std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
}

// ------------------------------------------------------- probe and selftest

/// [C137(6)] `probe memory`: a child takes the memory and reports each
/// MiB it holds; the probe reports how the child ended and its own
/// cgroup's `oom_kill` count (or why it cannot be read). Held in full:
/// code 0 and every MiB. Under an address-space limit the child cannot
/// reserve more, ends by itself, and the amount is what it reported, not
/// what was asked. Mutation caught: the amount taken from the request,
/// or the child's end not reported.
#[test]
fn the_memory_probe_reports_its_childs_steps_and_end() {
    let run = |cmd: &mut Command| {
        let output = cmd.stdin(Stdio::null()).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.starts_with(r#"{"probe":"memory","#), "{text}");
        let count_read = text
            .split_once(r#""oom_kill_after":"#)
            .is_some_and(|(_, rest)| rest.starts_with(|c: char| c.is_ascii_digit()));
        assert!(
            count_read || text.contains(r#""oom_kill_error":"#),
            "{text}"
        );
        text
    };
    let held = run(Command::new(&*SHIM).args(["probe", "memory", "8"]));
    assert!(
        held.contains(r#""asked_mib":8,"reached_mib":8,"code":0,"signal":null"#),
        "{held}"
    );
    if std::path::Path::new("/usr/bin/prlimit").exists() {
        let short = run(Command::new("/usr/bin/prlimit")
            .arg("--as=268435456")
            .arg(&*SHIM)
            .args(["probe", "memory", "1024"]));
        let reached: u64 = short
            .split_once(r#""reached_mib":"#)
            .and_then(|(_, rest)| rest.split(',').next())
            .and_then(|n| n.parse().ok())
            .unwrap();
        assert!(reached > 0 && reached < 256, "{short}");
        assert!(short.contains(r#""code":0,"signal":null"#), "{short}");
    } else {
        eprintln!("prlimit is missing: the probe under a limit is not tried");
    }
}

#[test]
fn probe_and_selftest_print_one_json_object() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(&*SHIM)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?} {output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(
            text.starts_with('{') && text.trim_end().ends_with('}') && text.lines().count() == 1,
            "{text}"
        );
        text
    };
    let me = rustix::process::geteuid().as_raw();
    let ids = run(&["probe", "ids", dir.path().to_str().unwrap()]);
    assert!(ids.contains(&format!("\"uid\":{me}")), "{ids}");
    let opened = run(&["probe", "open", "/etc/hostname", "/no/such/file"]);
    assert!(
        opened.contains(r#""ok":true,"kind":"file""#)
            && opened.contains(r#""ok":false,"errno":2,"errno_name":"ENOENT""#),
        "{opened}"
    );
    let target = dir.path().join("w");
    std::fs::create_dir(&target).unwrap();
    let written = run(&["probe", "write", target.to_str().unwrap()]);
    assert!(written.contains(r#""ok":true"#), "{written}");
    assert_eq!(
        std::fs::read_dir(&target).unwrap().count(),
        0,
        "the probe leaves nothing"
    );
    let forked = run(&["probe", "fork", "3"]);
    assert!(forked.contains(r#""started":3"#), "{forked}");
    let alloc = run(&["probe", "alloc", "8"]);
    assert!(alloc.contains(r#""reached_mib":8"#), "{alloc}");
    run(&["probe", "cpu"]);
    run(&["probe", "links"]);
    run(&[
        "probe",
        "connect",
        dir.path().join("none").to_str().unwrap(),
    ]);

    let selftest = run(&[
        "selftest",
        "--interpreter",
        "/bin/sh",
        "--tool",
        "/no/such/tool",
    ]);
    assert!(
        selftest.contains(&format!("\"arch\":\"{}\"", std::env::consts::ARCH)),
        "{selftest}"
    );
    assert!(
        selftest.contains(r#""path":"/bin/sh","ran":true"#),
        "{selftest}"
    );
    assert!(
        selftest.contains(r#""path":"/no/such/tool","ran":false"#),
        "{selftest}"
    );
    let mut release = String::new();
    if std::fs::File::open("/etc/os-release")
        .and_then(|mut f| f.read_to_string(&mut release))
        .is_ok()
    {
        assert!(selftest.contains("\"ID\":"), "{selftest}");
    }
}

/// [4.3-G] `selftest --out <file>` appends its object to the file, as one
/// line, and prints nothing; a file it cannot open ends it with 1 before
/// anything runs; a link is not followed.
#[test]
fn selftest_writes_its_answer_to_its_out_file() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("answer.log");
    std::fs::write(&out, "").unwrap();
    let output = Command::new(&*SHIM)
        .args([
            "selftest",
            "--out",
            out.to_str().unwrap(),
            "--interpreter",
            "/bin/sh",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    let written = std::fs::read_to_string(&out).unwrap();
    assert_eq!(written.lines().count(), 1, "{written}");
    assert!(
        written.contains(r#""path":"/bin/sh","ran":true"#),
        "{written}"
    );
    // No file: nothing is created and the self-test ends with 1.
    let missing = dir.path().join("missing.log");
    let output = Command::new(&*SHIM)
        .args(["selftest", "--out", missing.to_str().unwrap()])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(!missing.exists());
    // A link is not followed.
    let link = dir.path().join("link.log");
    std::os::unix::fs::symlink(&out, &link).unwrap();
    let output = Command::new(&*SHIM)
        .args(["selftest", "--out", link.to_str().unwrap()])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(std::fs::read_to_string(&out).unwrap(), written);
}

// ------------------------------------------------- attacks of the review

/// Whether a new pid namespace can be made here for `test`: root and
/// `unshare --pid`. Where it cannot, the test is skipped by name, unless
/// `OPENSEAT_TEST_AS_ROOT` is set, which makes it fail.
fn pid_namespace(test: &str) -> bool {
    let can = rustix::process::geteuid().is_root()
        && Command::new("unshare")
            .args(["--pid", "--fork", "--mount-proc", "true"])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
    if !can {
        assert!(
            std::env::var_os("OPENSEAT_TEST_AS_ROOT").is_none(),
            "{test}: a pid namespace cannot be made here and OPENSEAT_TEST_AS_ROOT is set"
        );
        eprintln!("skipped: {test} needs root and `unshare --pid`");
    }
    can
}

/// `shim` run as the first process of a new pid namespace.
fn in_pid_namespace(shim: &Command) -> Command {
    let mut outer = Command::new("unshare");
    outer
        .args(["--pid", "--fork", "--mount-proc", "--"])
        .arg(shim.get_program())
        .args(shim.get_args())
        .env_clear()
        .env("PATH", "/usr/bin:/bin");
    outer
}

/// Runs `command` for at most `limit`: where it takes longer, it and
/// every process beneath it are killed and the test fails, rather than
/// waits for ever.
fn status_within(mut command: Command, limit: Duration) -> std::process::ExitStatus {
    let mut child = command.spawn().unwrap();
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if started.elapsed() > limit {
            let mut tree = vec![i32::try_from(child.id()).unwrap()];
            let mut i = 0;
            while let Some(parent) = tree.get(i).copied() {
                let tasks = std::fs::read_dir(format!("/proc/{parent}/task"));
                for task in tasks.into_iter().flatten().flatten() {
                    let children =
                        std::fs::read_to_string(task.path().join("children")).unwrap_or_default();
                    tree.extend(
                        children
                            .split_whitespace()
                            .filter_map(|p| p.parse::<i32>().ok()),
                    );
                }
                i += 1;
            }
            for pid in tree {
                if let Some(pid) = rustix::process::Pid::from_raw(pid) {
                    let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
                }
            }
            let _ = child.wait();
            panic!("still running after {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether `program` is here for `test`; skipped by name where not.
fn have(program: &str, test: &str) -> bool {
    let here = Path::new(program).exists();
    if !here {
        eprintln!("skipped: {test} needs {program}");
    }
    here
}

/// The review's escape (finding 1): the command ignores TERM, forks a
/// child that makes a process group of its own, then moves itself into
/// that group, so that its own group is empty. It writes the child's pid
/// to `$OUT` and sleeps.
const ESCAPE: &str = r#"
$SIG{TERM} = 'IGNORE';
my $child = fork();
if ($child == 0) { setpgrp(0, 0); sleep 1000; exit 0; }
select(undef, undef, undef, 0.3);
setpgrp(0, $child) or die "setpgrp: $!";
open(my $out, '>', $ENV{OUT}) or die; print $out "$child\n"; close $out;
sleep 1000;
"#;

#[test]
fn a_command_that_leaves_its_group_is_still_ended_at_the_deadline() {
    let test = "a_command_that_leaves_its_group_is_still_ended_at_the_deadline";
    if !have("/usr/bin/perl", test) {
        return;
    }
    let b = Run::new(&[]);
    let status = status_within(
        b.command(&["--deadline", "1"], &["/usr/bin/perl", "-e", ESCAPE]),
        Duration::from_secs(20),
    );
    assert_eq!(status.code(), Some(128 + 9), "{}", b.log());
    let escaped: i32 = b.out().trim().parse().expect("the command wrote its child");
    assert!(
        !alive(escaped),
        "the child that left the group outlived the shim"
    );
    let record = b.record();
    assert!(record.deadline);
    assert_eq!(record.signal, Some(9));

    if !pid_namespace(test) {
        return;
    }
    let b = Run::new(&[]);
    let status = status_within(
        in_pid_namespace(&b.command(&["--deadline", "1"], &["/usr/bin/perl", "-e", ESCAPE])),
        Duration::from_secs(20),
    );
    assert_eq!(status.code(), Some(128 + 9), "{}", b.log());
    assert!(b.record().deadline);
}

#[test]
fn a_process_that_left_the_group_is_ended_when_the_command_ends() {
    let test = "a_process_that_left_the_group_is_ended_when_the_command_ends";
    if !have("/usr/bin/perl", test) {
        return;
    }
    // The child makes a session of its own; the command then ends.
    let script = r#"
my $child = fork();
if ($child == 0) { require POSIX; POSIX::setsid(); sleep 1000; exit 0; }
select(undef, undef, undef, 0.3);
open(my $out, '>', $ENV{OUT}) or die; print $out "$child\n"; close $out;
exit 4;
"#;
    let b = Run::new(&[]);
    let started = Instant::now();
    let output = b
        .command(&[], &["/usr/bin/perl", "-e", script])
        .output()
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(output.status.code(), Some(4), "{}", b.log());
    let escaped: i32 = b.out().trim().parse().unwrap();
    assert!(
        !alive(escaped),
        "a process in another session outlived the shim"
    );
}

/// Tries, from the command, `PTRACE_ATTACH` and `PTRACE_SEIZE` on its
/// parent (the shim) and reading its `environ` and `mem`; writes the error
/// numbers (0 for success) to `$OUT` as `attach seize environ mem`.
const TRACE: &str = r#"
import ctypes, os
libc = ctypes.CDLL(None, use_errno=True)
libc.ptrace.argtypes = [ctypes.c_long, ctypes.c_long, ctypes.c_void_p, ctypes.c_void_p]
shim = os.getppid()
def attempt(request):
    ctypes.set_errno(0)
    r = libc.ptrace(request, shim, None, None)
    return 0 if r == 0 else ctypes.get_errno()
result = [attempt(16), attempt(0x4206)]
for name in ("environ", "mem"):
    try:
        with open("/proc/%d/%s" % (shim, name), "rb") as f:
            f.read(1)
        result.append(0)
    except OSError as e:
        result.append(e.errno)
with open(os.environ["OUT"], "w") as out:
    out.write(" ".join(str(n) for n in result) + "\n")
# Where the shim was caught, it is left stopped: let it go on, so that the
# test fails rather than waits.
if 0 in result[:2]:
    os.kill(shim, 18)
"#;

/// The user the attacks run as when the tests run as root: root could
/// trace anything, so the shim and its command run as this user, with no
/// capability, as in a container.
const NOBODY: u32 = 65534;

#[test]
fn the_command_cannot_trace_the_shim_or_read_its_memory() {
    let test = "the_command_cannot_trace_the_shim_or_read_its_memory";
    if !have("/usr/bin/python3", test) {
        return;
    }
    let root = rustix::process::geteuid().is_root();
    let b = Run::new(&[]);
    if root {
        let top = b.run.parent().unwrap();
        for entry in [top, &b.run, &b.run.join("env"), &b.log] {
            std::os::unix::fs::chown(entry, Some(NOBODY), Some(NOBODY)).unwrap();
        }
    }
    let shim = b.command(&[], &["/usr/bin/python3", "-I", "-c", TRACE]);
    let as_user = |shim: &Command| {
        if !root {
            let mut c = Command::new(shim.get_program());
            c.args(shim.get_args());
            for (k, v) in shim.get_envs() {
                if let Some(v) = v {
                    c.env(k, v);
                }
            }
            return c;
        }
        let mut c = Command::new("setpriv");
        c.args([
            "--reuid",
            &NOBODY.to_string(),
            "--regid",
            &NOBODY.to_string(),
            "--clear-groups",
            "--inh-caps=-all",
            "--bounding-set=-all",
            "--",
        ])
        .arg(shim.get_program())
        .args(shim.get_args())
        .env_clear()
        .env("PATH", "/usr/bin:/bin");
        c
    };
    let output = as_user(&shim).output().unwrap();
    assert!(output.status.success(), "{output:?} {}", b.log());
    let eperm = Errno::PERM.raw_os_error().to_string();
    let eacces = Errno::ACCESS.raw_os_error().to_string();
    let expected = [
        eperm.as_str(),
        eperm.as_str(),
        eacces.as_str(),
        eacces.as_str(),
    ];
    let seen: Vec<String> = b.out().split_whitespace().map(str::to_owned).collect();
    assert_eq!(seen, expected, "attach, seize, environ, mem; {}", b.log());

    if !pid_namespace(test) || !root {
        return;
    }
    // As the first process of a pid namespace, as the review ran it.
    let b = Run::new(&[]);
    let top = b.run.parent().unwrap();
    for entry in [top, &b.run, &b.run.join("env"), &b.log] {
        std::os::unix::fs::chown(entry, Some(NOBODY), Some(NOBODY)).unwrap();
    }
    let shim = b.command(&[], &["/usr/bin/python3", "-I", "-c", TRACE]);
    let output = in_pid_namespace(&as_user(&shim)).output().unwrap();
    assert!(output.status.success(), "{output:?} {}", b.log());
    let seen: Vec<String> = b.out().split_whitespace().map(str::to_owned).collect();
    assert_eq!(seen, expected, "as pid 1; {}", b.log());
}

/// The review's forgery (finding 3): the command takes every temporary
/// name the shim used to try, writes its own record saying it was not
/// ended at its deadline, and then waits for the deadline, ignoring TERM.
const FORGE: &str = r#"
RUNDIR=$(dirname "$ENVFILE")
i=0
while [ $i -lt 64 ]; do
    : > "$RUNDIR/.exit.1.$i"; : > "$RUNDIR/.exit.$PPID.$i"; i=$((i+1))
done
printf 'status=0\noom_kills=0\ndeadline=false\n' > "$RUNDIR/exit"
trap '' TERM
while :; do sleep 0.1; done
"#;

#[test]
fn a_record_the_command_forged_is_replaced() {
    let test = "a_record_the_command_forged_is_replaced";
    let run = |namespace: bool| {
        let b = Run::new(&[]);
        let shim = b.command(&["--deadline", "1"], &["/bin/sh", "-c", FORGE]);
        let command = if namespace {
            in_pid_namespace(&shim)
        } else {
            shim
        };
        let status = status_within(command, Duration::from_secs(20));
        assert_eq!(status.code(), Some(128 + 9), "{}", b.log());
        let record = b.record();
        assert!(record.deadline, "the forged record was kept: {record:?}");
        assert_eq!(record.signal, Some(9));
    };
    run(false);
    if pid_namespace(test) {
        run(true);
    }
}

/// A `--version` that leaves a process in a session of its own holding
/// its output (finding 4).
#[test]
fn selftest_does_not_wait_past_its_limit_for_what_a_program_left_behind() {
    let test = "selftest_does_not_wait_past_its_limit_for_what_a_program_left_behind";
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("daemon");
    let tool = dir.path().join("fakever");
    std::fs::write(
        &tool,
        format!(
            "#!/bin/sh\nsetsid sleep 40 &\necho $! > {}\necho 'Python 3.12.0'\nexit 0\n",
            pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let shim = {
        let mut c = Command::new(&*SHIM);
        c.args(["selftest", "--interpreter"]).arg(&tool);
        c
    };
    let started = Instant::now();
    let mut copy = Command::new(shim.get_program());
    copy.args(shim.get_args());
    let output = copy.output().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains(r#""ran":false,"error":"did not answer within 10 s""#),
        "{text}"
    );
    let daemon: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        !alive(daemon),
        "what the program left behind outlived selftest"
    );

    if !pid_namespace(test) {
        return;
    }
    let started = Instant::now();
    let output = in_pid_namespace(&shim).output().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert!(output.status.success(), "{output:?}");
}

/// What an image can put at a name does not change `probe write`'s answer
/// (finding 5): a pipe, a dangling link and a directory beside it are not
/// what it writes, and a directory that is a link is refused with the
/// error number the kernel gave.
#[test]
fn probe_write_says_what_the_kernel_answered() {
    let dir = tempfile::tempdir().unwrap();
    let writable = dir.path().join("w");
    std::fs::create_dir(&writable).unwrap();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        writable.join("fifo"),
        FileType::Fifo,
        Mode::from_bits_truncate(0o600),
        0,
    )
    .unwrap();
    std::os::unix::fs::symlink("/no/such/target", writable.join("dangling")).unwrap();
    std::fs::create_dir(writable.join("sub")).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&writable, &link).unwrap();
    // A link above the target: the image's `/srv` leading to another
    // mount (S3 of the second review).
    let through = link.join("sub");
    let output = Command::new(&*SHIM)
        .args(["probe", "write"])
        .args([&writable, &link, &through])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains(&format!(
            r#"{{"target":"{}","ok":true}}"#,
            writable.display()
        )),
        "{text}"
    );
    // A link, as the last component or above it, is refused as one.
    for target in [&link, &through] {
        assert!(
            text.contains(&format!(
                r#""target":"{}","ok":false,"errno":40,"errno_name":"ELOOP""#,
                target.display()
            )),
            "{text}"
        );
    }
    assert_eq!(text.matches(r#""refused":"link""#).count(), 2, "{text}");
    assert_eq!(std::fs::read_dir(&writable).unwrap().count(), 3, "{text}");
    assert!(
        std::fs::read_dir(writable.join("sub"))
            .unwrap()
            .next()
            .is_none()
    );

    // `open` and `ids` the same.
    std::fs::write(writable.join("file"), b"x").unwrap();
    let opened = Command::new(&*SHIM)
        .args(["probe", "open"])
        .arg(writable.join("file"))
        .arg(link.join("file"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&opened.stdout);
    assert!(text.contains(r#""ok":true,"kind":"file""#), "{text}");
    assert_eq!(text.matches(r#""refused":"link""#).count(), 1, "{text}");
    let ids = Command::new(&*SHIM)
        .args(["probe", "ids"])
        .arg(&through)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&ids.stdout);
    assert!(
        text.contains(r#""dir_errno":40"#) && text.contains(r#""dir_refused":"link""#),
        "{text}"
    );
}

// ------------------------------------------- attacks of the second review

/// What the command plants as the record: no deadline, status 0.
const PLANTED: &str = "status=0\noom_kills=0\ndeadline=false\n";

/// Whether the test may mount file systems: as root. Where not, the test
/// is skipped by name, unless `OPENSEAT_TEST_AS_ROOT` is set, which makes
/// it fail.
fn can_mount(test: &str) -> bool {
    let root = rustix::process::geteuid().is_root();
    if !root {
        assert!(
            std::env::var_os("OPENSEAT_TEST_AS_ROOT").is_none(),
            "{test} needs root and OPENSEAT_TEST_AS_ROOT is set"
        );
        eprintln!("skipped: {test} needs root to mount a small file system");
    }
    root
}

/// A small `tmpfs` mounted for a test, undone when dropped.
struct Tmpfs(PathBuf);

impl Tmpfs {
    fn mount(on: &Path, options: &str) -> Tmpfs {
        let status = Command::new("mount")
            .args(["-t", "tmpfs", "-o", options, "tmpfs"])
            .arg(on)
            .status()
            .unwrap();
        assert!(status.success(), "mount tmpfs on {on:?}");
        Tmpfs(on.to_path_buf())
    }
}

impl Drop for Tmpfs {
    fn drop(&mut self) {
        let _ = Command::new("umount").arg("-l").arg(&self.0).status();
    }
}

/// The names in `dir` that start with `.exit.`: reserved records.
fn reserved(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with(".exit."))
        .collect()
}

/// Fills the file system of the runtime directory: every block, or every
/// inode.
const FILL_BLOCKS: &str = r#"dd if=/dev/zero of="$RUNDIR/fill" bs=4096 2>/dev/null"#;
const FILL_INODES: &str = r#"i=0; while true > "$RUNDIR/f$i"; do i=$((i+1)); done 2>/dev/null"#;

/// C115, S1 of the second review: the command plants `exit`, then fills
/// the file system, so that no new record could be written. The record
/// was reserved before the command started, and is the shim's.
#[test]
fn a_planted_record_does_not_stand_when_the_command_fills_the_file_system() {
    let test = "a_planted_record_does_not_stand_when_the_command_fills_the_file_system";
    if !can_mount(test) {
        return;
    }
    for (options, fill) in [
        ("size=128k,nr_inodes=1000", FILL_BLOCKS),
        ("size=4m,nr_inodes=16", FILL_INODES),
    ] {
        let b = Run::new(&[]);
        let _mounted = Tmpfs::mount(&b.run, options);
        b.write_env();
        let script = format!(
            r#"RUNDIR=$(dirname "$ENVFILE"); printf '{PLANTED}' > "$RUNDIR/exit"; {fill}; exit 7"#
        );
        let output = b.sh(&script);
        assert_eq!(output.status.code(), Some(7), "{options}: {}", b.log());
        let record = b.record();
        assert_eq!(
            record.status,
            Some(7),
            "{options}: the planted record stood"
        );
        assert!(reserved(&b.run).is_empty(), "{options}");
    }
}

/// The file system is full before the shim starts, so that it cannot
/// reserve the record; the command takes what the environment file left
/// free again. There is no record, and the planted one is gone.
#[test]
fn a_planted_record_is_removed_when_no_record_can_be_reserved() {
    let test = "a_planted_record_is_removed_when_no_record_can_be_reserved";
    if !can_mount(test) {
        return;
    }
    let b = Run::new(&[]);
    let _mounted = Tmpfs::mount(&b.run, "size=64k,nr_inodes=1000");
    b.write_env();
    std::fs::write(b.run.join("exit"), PLANTED).unwrap();
    let full = Command::new("/bin/sh")
        .args([
            "-c",
            &format!(
                "RUNDIR={}; {FILL_BLOCKS}; {FILL_INODES}; true",
                b.run.display()
            ),
        ])
        .status()
        .unwrap();
    assert!(full.success());
    let output = b.sh(&format!(
        r#"RUNDIR=$(dirname "$ENVFILE"); {FILL_BLOCKS}; {FILL_INODES}; exit 7"#
    ));
    assert_eq!(output.status.code(), Some(7), "{}", b.log());
    assert!(
        std::fs::symlink_metadata(b.run.join("exit")).is_err(),
        "the planted record stood: {}",
        b.log()
    );
    assert!(b.log().contains("could not be reserved"), "{}", b.log());
    assert!(reserved(&b.run).is_empty());
}

/// The command finds the shim's reserved file and puts its own in its
/// place under the same name, or gives it a second name, or writes into
/// it. In the first two cases there is no record; in the last the shim's
/// record is written over what the command wrote.
#[test]
fn the_command_cannot_make_the_reserved_record_its_own() {
    let test = "the_command_cannot_make_the_reserved_record_its_own";
    let cases = [
        (r#"rm -f "$f"; printf '{PLANTED}' > "$f""#, false),
        (r#"ln "$f" "$RUNDIR/held""#, false),
        (r#"printf '{PLANTED}{PLANTED}{PLANTED}' > "$f""#, true),
    ];
    let run = |namespace: bool| {
        for (attack, kept) in cases {
            let b = Run::new(&[]);
            let attack = attack.replace("{PLANTED}", PLANTED);
            let script = format!(
                r#"RUNDIR=$(dirname "$ENVFILE"); found=0
for f in "$RUNDIR"/.exit.*; do [ -f "$f" ] || continue; found=1; {attack}; done
printf '{PLANTED}' > "$RUNDIR/exit"; [ $found = 1 ] && exit 7; exit 9"#
            );
            let shim = b.command(&[], &["/bin/sh", "-c", &script]);
            let command = if namespace {
                in_pid_namespace(&shim)
            } else {
                shim
            };
            let status = status_within(command, Duration::from_secs(20));
            assert_eq!(status.code(), Some(7), "{attack}: {}", b.log());
            if kept {
                assert_eq!(b.record().status, Some(7), "{attack}: {}", b.log());
            } else {
                assert!(
                    std::fs::symlink_metadata(b.run.join("exit")).is_err(),
                    "{attack}: a record stood: {}",
                    b.log()
                );
                assert!(b.log().contains("cannot be written"), "{}", b.log());
            }
            assert!(reserved(&b.run).is_empty(), "{attack}");
        }
    };
    run(false);
    if pid_namespace(test) {
        run(true);
    }
}

/// S4 of the second review: a pipe at `os-release` (an image layer can
/// hold one) does not hold `selftest`; a pipe is not a regular file and
/// is not read. Made in a mount namespace of its own, as root.
#[test]
fn selftest_does_not_wait_on_a_pipe_at_os_release() {
    let test = "selftest_does_not_wait_on_a_pipe_at_os_release";
    if !can_mount(test) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("fifo");
    let out = dir.path().join("out");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &fifo,
        FileType::Fifo,
        Mode::from_bits_truncate(0o644),
        0,
    )
    .unwrap();
    // Onto both names; where `/etc/os-release` is a link, the first mount
    // lands on what it leads to.
    let script = format!(
        "for f in /etc/os-release /usr/lib/os-release; do \
         if [ -e $f ]; then mount --bind {fifo} $f || exit 90; fi; done; \
         [ -p /usr/lib/os-release ] || [ -p /etc/os-release ] || exit 91; \
         exec {shim} selftest > {out}",
        fifo = fifo.display(),
        shim = *SHIM,
        out = out.display()
    );
    let mut command = Command::new("unshare");
    command.args([
        "--mount",
        "--propagation",
        "private",
        "/bin/sh",
        "-c",
        &script,
    ]);
    let started = Instant::now();
    let status = status_within(command, Duration::from_secs(20));
    assert!(status.success(), "{status:?}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    let text = std::fs::read_to_string(&out).unwrap();
    assert!(text.starts_with(r#"{"os_release":{}"#), "{text}");
}

/// [4.3-F] `remove-owned`: a run's directory holding a tree of the id is
/// removed; one without, a file and a link are left (B2: a deleted
/// space's runs found by ownership).
#[test]
fn maint_remove_owned_removes_only_the_runs_holding_a_tree_of_the_id() {
    let dir = tempfile::tempdir().unwrap();
    let runs = dir.path().join("runs");
    std::fs::create_dir_all(runs.join("r1/work")).unwrap();
    std::fs::create_dir_all(runs.join("r2/output")).unwrap();
    std::fs::create_dir_all(runs.join("r3/other")).unwrap();
    std::fs::write(runs.join("file"), b"x").unwrap();
    std::os::unix::fs::symlink(dir.path(), runs.join("link")).unwrap();
    let me = rustix::process::geteuid().as_raw().to_string();
    let other = (rustix::process::geteuid().as_raw() + 1).to_string();
    let left = |runs: &Path| {
        let mut names: Vec<String> = std::fs::read_dir(runs)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    let out = maint(&[s("remove-owned"), &runs, s(&other)]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(left(&runs), ["file", "link", "r1", "r2", "r3"]);
    let out = maint(&[s("remove-owned"), &runs, s(&me)]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(left(&runs), ["file", "link", "r3"]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("r1"));
    assert_eq!(maint(&[s("remove-owned"), &runs]).status.code(), Some(2));
}

/// [4.3-F] `probe --out` appends the answer to a file, and `userns` and
/// `limits` answer.
#[test]
fn a_probe_writes_its_answer_to_the_file_it_is_given() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("probe.log");
    std::fs::write(&out, b"").unwrap();
    for mode in ["userns", "limits"] {
        let status = Command::new(&*SHIM)
            .args(["probe", "--out", out.to_str().unwrap(), mode])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(status.status.success(), "{status:?}");
        assert!(status.stdout.is_empty());
    }
    let text = std::fs::read_to_string(&out).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(
        lines[0].starts_with(r#"{"probe":"userns","results":[{"target":"unshare(0)""#),
        "{text}"
    );
    assert!(lines[1].contains(r#""open_files":{"soft":"#), "{text}");
    let link = dir.path().join("link.log");
    std::os::unix::fs::symlink(&out, &link).unwrap();
    let refused = Command::new(&*SHIM)
        .args(["probe", "--out", link.to_str().unwrap(), "limits"])
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1), "a link is not followed");
}

/// [Stage 6, C46, C49] The probes of a content pod: several in one
/// command, an answer each; the processes `/proc` shows; a child signalled
/// by its parent; and a probe that only `KILL` ends early.
#[test]
fn a_sequence_of_probes_answers_each_and_stay_is_ended_only_by_kill() {
    let output = Command::new(&*SHIM)
        .args(["probe", "seq", "procs", "+", "signal", "+", "limits"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert!(
        lines[0].starts_with(r#"{"probe":"procs","count":"#),
        "{text}"
    );
    assert!(lines[0].contains(r#""name":"#), "{text}");
    assert!(
        lines[1].starts_with(r#"{"probe":"signal","term":{"target":"TERM","ok":true}"#),
        "{text}"
    );
    assert!(lines[1].contains(r#""ended_by":15"#), "{text}");
    assert!(lines[2].starts_with(r#"{"probe":"limits""#), "{text}");
    // A sequence in a sequence, an empty part and no probe are refused.
    for bad in [
        &["probe", "seq"][..],
        &["probe", "seq", "procs", "+"],
        &["probe", "seq", "seq", "procs"],
        &["probe", "stay", "61"],
    ] {
        let status = Command::new(&*SHIM).args(bad).output().unwrap();
        assert_eq!(status.status.code(), Some(2), "{bad:?}");
    }
    // `stay` does not act on `TERM`; `KILL` ends it.
    let mut child = Command::new(&*SHIM)
        .args(["probe", "stay", "30"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = [0u8; 16];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut first)
        .unwrap();
    term(child.id());
    std::thread::sleep(Duration::from_millis(300));
    assert!(child.try_wait().unwrap().is_none(), "TERM ended it");
    child.kill().unwrap();
    child.wait().unwrap();
}

/// [C140(2)] A watched tree past its limit ends the workload, as the
/// deadline does, and the shim exits with the tree's status; the log says
/// why. With a short interval given, no test waits 5 s. Mutation caught:
/// a tree past its limit left to grow.
#[test]
fn a_watched_tree_past_its_limit_ends_the_workload() {
    let b = Run::new(&[]);
    let tree = b.run.join("tree");
    std::fs::create_dir(&tree).unwrap();
    let watch = format!("1000:100:{}", tree.display());
    let started = Instant::now();
    let script = format!(
        "head -c 5000 /dev/zero > '{}/big'; sleep 60",
        tree.display()
    );
    let output = b
        .command(
            &["--watch", &watch, "--watch-every", "50"],
            &["/bin/sh", "-c", &script],
        )
        .output()
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        output.status.code(),
        Some(i32::from(openseat_shim::watch::TREE_LIMIT_STATUS))
    );
    let record = b.record();
    assert!(!record.deadline);
    // C157(3): the record claims the tree limit; the workload's own end
    // (here a signal of the shim's) stays in it.
    assert_eq!(record.tree_limit, Some(true), "{record:?}");
    assert_ne!(
        record.status,
        Some(i32::from(openseat_shim::watch::TREE_LIMIT_STATUS))
    );
    let log = b.log();
    assert!(
        log.contains("past its limit") && log.contains("more than 1000 bytes"),
        "{log}"
    );
}

/// [C157(3)] A workload that exits with the tree limit's status by itself,
/// its trees within their limits, gives that status, and the record makes
/// no claim of the limit: the status alone is no proof. Mutation caught:
/// the claim set from the status.
#[test]
fn a_workload_that_exits_251_itself_claims_no_tree_limit() {
    let b = Run::new(&[]);
    let tree = b.run.join("tree");
    std::fs::create_dir(&tree).unwrap();
    let watch = format!("100000:100:{}", tree.display());
    let code = openseat_shim::watch::TREE_LIMIT_STATUS;
    let output = b
        .command(
            &["--watch", &watch, "--watch-every", "50"],
            &["/bin/sh", "-c", &format!("sleep 0.2; exit {code}")],
        )
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(i32::from(code)));
    let record = b.record();
    assert_eq!(record.tree_limit, Some(false), "{record:?}");
    assert_eq!(record.status, Some(i32::from(code)));
    assert!(!b.log().contains("past its limit"), "{}", b.log());
}

/// [C140(2)] Within its limits, a watched tree changes nothing: the
/// workload's own status is the shim's; and past its entries a tree is
/// over too.
#[test]
fn a_watched_tree_within_its_limits_changes_nothing() {
    let b = Run::new(&[]);
    let tree = b.run.join("tree");
    std::fs::create_dir(&tree).unwrap();
    let watch = format!("100000:100:{}", tree.display());
    let script = format!("echo x > '{}/small'; sleep 0.3; exit 3", tree.display());
    let output = b
        .command(
            &["--watch", &watch, "--watch-every", "50"],
            &["/bin/sh", "-c", &script],
        )
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));

    let b = Run::new(&[]);
    let tree = b.run.join("tree");
    std::fs::create_dir(&tree).unwrap();
    let watch = format!("100000:3:{}", tree.display());
    let script = format!(
        "for n in 1 2 3 4 5 6; do : > '{}/f'$n; done; sleep 60",
        tree.display()
    );
    let output = b
        .command(
            &["--watch", &watch, "--watch-every", "50"],
            &["/bin/sh", "-c", &script],
        )
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(i32::from(openseat_shim::watch::TREE_LIMIT_STATUS))
    );
    assert!(b.log().contains("more than 3 entries"), "{}", b.log());
}

/// [C140(2)] The deadline wins over a tree that passes its limit later:
/// the status is the deadline's.
#[test]
fn the_deadline_is_not_read_as_a_tree_past_its_limit() {
    let b = Run::new(&[]);
    let output = b
        .command(
            &[
                "--deadline",
                "1",
                "--watch",
                &format!("1:1:{}", b.run.join("none").display()),
                "--watch-every",
                "50",
            ],
            &["sleep", "60"],
        )
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(128 + 15));
    assert!(b.record().deadline);
}

/// [C153(2)] A run whose deadline file already holds a deadline that has
/// passed does no work: the command is not started, the shim says so, and
/// the record says what a deadline says.
#[test]
fn a_command_whose_deadline_passed_before_it_started_is_not_started() {
    let b = Run::new(&[]);
    let file = b.run.join("deadline");
    std::fs::write(&file, "boottime 1\n").unwrap();
    let marker = b.run.join("started");
    let output = b
        .command(
            &["--deadline-file", file.to_str().unwrap()],
            &["/bin/sh", "-c", &format!("touch {}", marker.display())],
        )
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(143));
    assert!(!marker.exists(), "the command ran");
    let record = b.record();
    assert!(record.deadline && record.moved_deadline, "{record:?}");
    assert_eq!(record.status, Some(143));
    assert!(b.log().contains("deadline had passed"), "{}", b.log());
}

/// A deadline that has not passed, or no file, or one not yet in form,
/// starts the command as before.
#[test]
fn a_command_whose_deadline_is_ahead_or_unreadable_is_started() {
    for text in [None, Some("boottime 99999999999\n"), Some("garbage")] {
        let b = Run::new(&[]);
        let file = b.run.join("deadline");
        if let Some(text) = text {
            std::fs::write(&file, text).unwrap();
        }
        let output = b
            .command(
                &["--deadline-file", file.to_str().unwrap()],
                &["/bin/sh", "-c", "echo ran >> \"$OUT\""],
            )
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{text:?}");
        assert_eq!(b.out().trim(), "ran", "{text:?}");
    }
}
