//! The shim's binary run as a child (stage 4, piece 4.3-B): `exec`,
//! `relay`, `maint`, `probe` and `selftest`, and the exit record read as
//! claims.
//!
//! Run here, the shim is not the first process of a pid namespace: it
//! makes itself the reaper of its descendants instead, which is how the
//! tests see that every child is reaped.

use openseat_shim::{envfile, exit};
use rustix::fs::{FileType, Mode, OFlags};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const SHIM: &str = env!("CARGO_BIN_EXE_shim");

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

    fn command(&self, extra: &[&str], command: &[&str]) -> Command {
        let mut c = Command::new(SHIM);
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

#[test]
#[ignore = "signals are not passed on: rustix gives sigaction, sigprocmask and sigwait only as \
            unsafe functions, which the workspace forbids (see src/exec.rs and the report of 4.3-B)"]
fn term_reaches_the_whole_group() {
    let b = Run::new(&[]);
    let mut child = b
        .command(
            &[],
            &["/bin/sh", "-c", r#"sleep 60 & echo $! > "$OUT"; wait"#],
        )
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while b.out().trim().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let pid: i32 = b.out().trim().parse().unwrap();
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap(),
        rustix::process::Signal::TERM,
    )
    .unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(128 + 15));
    assert!(!alive(pid));
    assert_eq!(b.record().signal, Some(15));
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
    for args in [
        &[][..],
        &["exec"],
        &["exec", "--log", "/x", "--", "true"],
        &["bogus"],
        &["maint"],
        &["maint", "mkdir", "/x"],
        &["probe"],
        &["probe", "alloc", "-1"],
        &["selftest", "--interpreter"],
        &["relay", "--port", "3128", "--", "true"],
    ] {
        let output = Command::new(SHIM).args(args).output().unwrap();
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
    let output = Command::new(SHIM)
        .args(["relay", "--socket"])
        .arg(&socket)
        .args(["--port", &port.to_string(), "--log"])
        .arg(&log)
        .args(["--", "/bin/sh", "-c"])
        .arg(format!(
            "{SHIM} probe net {address}; n=0; while [ ! -e {} ] && [ $n -lt 200 ]; do sleep 0.05; n=$((n+1)); done; test -e {}",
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
    let output = Command::new(SHIM)
        .args(["relay", "--socket"])
        .arg(&socket)
        .args(["--port", &port.to_string(), "--log"])
        .arg(&log)
        .args(["--", "/bin/sh", "-c", "exit 91"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
}

// ------------------------------------------------------------------- maint

fn maint(args: &[&Path]) -> Output {
    Command::new(SHIM).arg("maint").args(args).output().unwrap()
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
    // Unpacking again into a tree that has those names is refused.
    let again = maint(&[s("unpack"), &archive, &into, s(&me), s(&gid)]);
    assert_eq!(again.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&again.stderr).contains("`a/`"),
        "{again:?}"
    );
    // Limits are passed on.
    let small = dir.path().join("small");
    let refused = Command::new(SHIM)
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

#[test]
fn probe_and_selftest_print_one_json_object() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(SHIM)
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
        opened.contains(r#""ok":true"#) && opened.contains(r#""ok":false"#),
        "{opened}"
    );
    let target = dir.path().join("w");
    let written = run(&["probe", "write", target.to_str().unwrap()]);
    assert!(written.contains(r#""ok":true"#), "{written}");
    assert!(!target.exists(), "the probe leaves nothing");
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
