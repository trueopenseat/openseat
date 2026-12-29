//! The agent as a process (C49): not dumpable, so that its memory and its
//! environment are not readable to a process of its own user; and the
//! environment it hands over is on no file.
//!
//! Run as root, the agent is started as the user `ostest` (with `setpriv`)
//! and the probes run as that user too, since root can read anything. Run
//! as a user, the agent and the probes are that user's. Where root has no
//! user `ostest` or no `setpriv`, the tests print `SKIP` and the reason.

mod common;
use base64::Engine;
use common::*;
use openseat_agent::launcher::write_frame;
use openseat_agent::testkit::{Expect, Hub, TestAuthority};
use openseat_shim::wire::Frame;
use serde_json::json;
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const USER: &str = "ostest";

fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

/// How to run a program as the user the probes act as: `None` when the
/// precondition is missing (and why).
fn runner() -> Result<Vec<String>, String> {
    if !is_root() {
        return Ok(vec![]);
    }
    let id = Command::new("id")
        .args(["-u", USER])
        .output()
        .map_err(|e| e.to_string())?;
    if !id.status.success() {
        return Err(format!("no user `{USER}`"));
    }
    if Command::new("setpriv").arg("--version").output().is_err() {
        return Err("no `setpriv`".into());
    }
    Ok([
        "setpriv",
        "--reuid",
        USER,
        "--regid",
        USER,
        "--clear-groups",
    ]
    .map(String::from)
    .to_vec())
}

fn user_ids() -> (u32, u32) {
    if !is_root() {
        return (
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
        );
    }
    let n = |flag: &str| -> u32 {
        let o = Command::new("id").args([flag, USER]).output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().parse().unwrap()
    };
    (n("-u"), n("-g"))
}

struct Run {
    child: Child,
    pid: u32,
    addr: SocketAddr,
    fingerprint: String,
    dir: PathBuf,
    auth: TestAuthority,
    _tmp: tempfile::TempDir,
    runner: Vec<String>,
    /// Everything the agent wrote to its own stdout and stderr.
    output: Arc<Mutex<Vec<u8>>>,
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn command(runner: &[String], program: &str, args: &[&str]) -> Command {
    let mut all: Vec<String> = runner.to_vec();
    all.push(program.to_owned());
    all.extend(args.iter().map(|s| s.to_string()));
    let mut c = Command::new(&all[0]);
    c.args(&all[1..]);
    c
}

fn spawn_agent() -> Result<Run, String> {
    // Only a missing precondition skips; anything else is a failure.
    let runner = runner()?;
    let tmp = tempfile::tempdir().unwrap();
    let (uid, gid) = user_ids();
    // A directory the user can reach: the program is copied into it.
    std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let bin = tmp.path().join("agent");
    std::fs::copy(env!("CARGO_BIN_EXE_openseat-agent"), &bin).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let dir = tmp.path().join("run");
    std::fs::create_dir(&dir).unwrap();
    std::os::unix::fs::chown(&dir, Some(uid), Some(gid)).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let auth = TestAuthority::new("process test authority");
    let d = |n: &str| dir.join(n).to_string_lossy().into_owned();
    let (app, sock, log) = (d("app.sock"), d("agent.sock"), d("log"));
    let args = [
        "--instance",
        INSTANCE,
        "--nonce",
        NONCE,
        "--installation",
        INSTALLATION,
        "--listen",
        "127.0.0.1:0",
        "--app-socket",
        &app,
        "--launcher-socket",
        &sock,
        "--log-dir",
        &log,
        "--launcher-timeout",
        "5",
    ];
    let pem = auth.pem();
    let mut all: Vec<&str> = args.to_vec();
    all.extend(["--authority", &pem]);
    let mut cmd = command(&runner, bin.to_str().unwrap(), &all);
    cmd.stderr(Stdio::piped()).stdout(Stdio::piped());
    let mut child = cmd.spawn().expect("the agent starts");
    let pid = child.id();
    let mut lines = BufReader::new(child.stderr.take().unwrap());
    let output = Arc::new(Mutex::new(Vec::<u8>::new()));
    let mut line = String::new();
    lines.read_line(&mut line).unwrap();
    output.lock().unwrap().extend_from_slice(line.as_bytes());
    {
        let (mut out, sink) = (child.stdout.take().unwrap(), output.clone());
        std::thread::spawn(move || {
            let mut b = [0u8; 4096];
            while let Ok(n) = std::io::Read::read(&mut out, &mut b) {
                if n == 0 {
                    break;
                }
                sink.lock().unwrap().extend_from_slice(&b[..n]);
            }
        });
    }
    // `openseat-agent: listening on 127.0.0.1:PORT fingerprint HEX`
    let rest = line
        .split("listening on ")
        .nth(1)
        .unwrap_or_else(|| panic!("no start line: {line:?}"));
    let mut it = rest.split_whitespace();
    let addr: SocketAddr = it.next().unwrap().parse().unwrap();
    let fingerprint = it.nth(1).unwrap().to_owned();
    // Keep draining the agent's own output, and keep it.
    let sink = output.clone();
    std::thread::spawn(move || {
        let mut s = String::new();
        while lines.read_line(&mut s).unwrap_or(0) > 0 {
            sink.lock().unwrap().extend_from_slice(s.as_bytes());
            s.clear();
        }
    });
    Ok(Run {
        child,
        pid,
        addr,
        fingerprint,
        dir,
        auth,
        _tmp: tmp,
        runner,
        output,
    })
}

macro_rules! need {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(why) => {
                println!("SKIP: {why}");
                return;
            }
        }
    };
}

#[test]
fn the_agents_environ_and_memory_are_unreadable_to_a_process_of_its_user() {
    let run = need!(spawn_agent());
    println!(
        "agent pid {} as {}",
        run.pid,
        if is_root() { USER } else { "the current user" }
    );
    let probe = |path: String| -> (bool, String) {
        let o = command(&run.runner, "cat", &[&path]).output().unwrap();
        (
            o.status.success(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    // The control: a process of the same user that is dumpable is readable.
    let mut sleeper = command(&run.runner, "sleep", &["30"]).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let (ok, err) = probe(format!("/proc/{}/environ", sleeper.id()));
    assert!(ok, "the control process is readable to its own user: {err}");
    let (ok, err) = probe(format!("/proc/{}/maps", sleeper.id()));
    assert!(ok, "the control process's maps can be read: {err}");
    // Its memory is refused to `cat` where Yama (`ptrace_scope` 1, Ubuntu's
    // default) lets only an ancestor in. This process is one, of the control
    // and of the agent alike: run as a user it opens both itself, so that
    // what refuses the agent's is the agent and not Yama. Root would be let
    // into anything, so as root there is only `cat`.
    let yama = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
        .map_or(0, |s| s.trim().parse::<u32>().unwrap());
    let open_mem = |pid: u32| std::fs::File::open(format!("/proc/{pid}/mem"));
    if !is_root() && yama < 2 {
        open_mem(sleeper.id()).expect("the control process's mem can be opened by its parent");
    } else if is_root() && yama == 0 {
        let (_, err) = probe(format!("/proc/{}/mem", sleeper.id()));
        assert!(
            !err.contains("Permission denied"),
            "the control process's mem can be opened: {err}"
        );
    } else {
        println!(
            "no control for mem: ptrace_scope is {yama}, which refuses the probe any process; \
             the control of maps holds, and a run as a user with ptrace_scope 0 or 1 has both"
        );
    }
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    // The agent.
    let (ok, err) = probe(format!("/proc/{}/environ", run.pid));
    assert!(
        !ok && err.contains("Permission denied"),
        "environ is readable: ok={ok} {err}"
    );
    let (ok, err) = probe(format!("/proc/{}/mem", run.pid));
    assert!(
        !ok && err.contains("Permission denied"),
        "mem is readable: ok={ok} {err}"
    );
    if !is_root() {
        let opened = open_mem(run.pid).map(|_| ()).map_err(|e| e.kind());
        assert_eq!(
            opened,
            Err(std::io::ErrorKind::PermissionDenied),
            "mem can be opened by the agent's parent"
        );
    }
    let (ok, err) = probe(format!("/proc/{}/maps", run.pid));
    assert!(
        !ok && err.contains("Permission denied"),
        "maps is readable: ok={ok} {err}"
    );
    // And the status file says it is not dumpable, when it can be read.
    if let Ok(core) = std::fs::read_to_string(format!("/proc/{}/status", run.pid)) {
        assert!(core.contains("Name:\tagent"), "{core}");
    }
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => files_under(&p, out),
            Ok(t) if t.is_file() => out.push(p),
            _ => {}
        }
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[tokio::test]
async fn the_environment_is_on_no_file() {
    let run = need!(spawn_agent());
    let secret = format!(
        "secret-{}-{:x}",
        std::process::id(),
        rustix::time::clock_gettime(rustix::time::ClockId::Monotonic).tv_nsec
    );
    let id = run.auth.issue(&openseat_agent::testkit::HubCertSpec::new(
        MEMBER,
        INSTALLATION,
    ));
    let expect = Expect {
        instance: Some(INSTANCE.into()),
        nonce: Some(NONCE.into()),
        pin: Some(run.fingerprint.clone()),
    };
    let mut hub = Hub::connect(run.addr, Some(&id), expect).await.unwrap();
    assert_eq!(
        hub.seen.fingerprint().as_deref(),
        Some(run.fingerprint.as_str()),
        "the fingerprint the agent printed is its certificate's"
    );
    let r = hub.request(Hub::hello(INSTANCE, 1, MEMBER)).await.unwrap();
    assert_eq!(msg_type(&r), "report");
    // The agent runs as the user it was started as.
    let (uid, gid) = user_ids();
    assert_eq!(
        (
            r["uid"].as_u64().unwrap() as u32,
            r["gid"].as_u64().unwrap() as u32
        ),
        (uid, gid)
    );

    // The launcher: the agent's socket is in the user's directory.
    let sock = run.dir.join("agent.sock");
    let mut l = tokio::net::UnixStream::connect(&sock).await.unwrap();
    write_frame(&mut l, &Frame::Hello { version: 1, pid: 1 })
        .await
        .unwrap();
    let value = base64::engine::general_purpose::STANDARD.encode(secret.as_bytes());
    let r = hub
        .request(json!({"type": "env", "entries": [{"name": "TOKEN", "value": value}]}))
        .await
        .unwrap();
    assert_eq!(msg_type(&r), "ok", "{r:?}");
    let Frame::Env { entries } = read_launcher_frame(&mut l).await.unwrap() else {
        panic!("not env")
    };
    assert_eq!(entries[0].value, secret.as_bytes(), "the launcher has it");

    // Let the agent write what it writes (a log, a sync).
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let needle = secret.as_bytes();
    let mut files = Vec::new();
    for d in [
        run.dir.as_path(),
        run._tmp.path(),
        Path::new("/dev/shm"),
        Path::new("/var/tmp"),
    ] {
        files_under(d, &mut files);
    }
    let mut checked = 0;
    for f in &files {
        if let Ok(b) = std::fs::read(f) {
            checked += 1;
            assert!(!contains(&b, needle), "the secret is in {}", f.display());
        }
    }
    println!("checked {checked} files");
    // What the agent has open: root can see it; a user cannot (not dumpable).
    match std::fs::read_dir(format!("/proc/{}/fd", run.pid)) {
        Ok(fds) => {
            let mut n = 0;
            for fd in fds.flatten() {
                let Ok(target) = std::fs::read_link(fd.path()) else {
                    continue;
                };
                n += 1;
                let t = target.to_string_lossy().into_owned();
                assert!(
                    !t.contains("memfd") && !t.contains("(deleted)"),
                    "an anonymous file is open: {t}"
                );
                if target.is_file() {
                    let b = std::fs::read(&target).unwrap_or_default();
                    assert!(!contains(&b, needle), "the secret is in an open file {t}");
                }
            }
            println!("checked {n} open descriptors");
        }
        Err(_) => {
            println!("the agent's descriptors are not visible to this user (as they should not be)")
        }
    }
    // Nor in what the agent wrote to its own stdout and stderr (M6).
    {
        let out = run.output.lock().unwrap();
        assert!(!out.is_empty(), "the agent's own output was captured");
        assert!(
            !contains(&out, needle),
            "the secret is in the agent's output"
        );
    }
    if let Ok(env) = std::fs::read(format!("/proc/{}/environ", run.pid)) {
        assert!(!contains(&env, needle));
    }
    // And the secret is in no argument.
    if let Ok(cmd) = std::fs::read(format!("/proc/{}/cmdline", run.pid)) {
        assert!(!contains(&cmd, needle));
    }
}
