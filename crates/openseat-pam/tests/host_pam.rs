//! `openseat-pam` on a host, as root, through its real units and the
//! host's real PAM: the accounts of `tests/e2e/host/pam-accounts.sh`, the
//! service file of `packaging/pam.d/openseat` (as `openseat-test`), and
//! the packaged units with the program's path, its configuration and the
//! socket rewritten. `scripts/host-tests.sh` sets all of it up and runs
//! these tests one at a time.
//!
//! These are host tests. They FAIL on a machine that was not set up for
//! them, unless `OPENSEAT_SKIP_HOST_TESTS=1` asks for the skip by name; a
//! security test that skips itself silently looks like one that passed.
//!
//! The program serves only the Hub's user, so every request is sent by a
//! child process running as `openseat`: this test program again, in its
//! client mode (`client_mode` below).
#![cfg(target_os = "linux")]

use openseat_pam::answer::REFUSAL_AFTER;
use openseat_pam::checks::{Directory, Nss};
use openseat_types::pam_protocol::{Answer, Request, decode_answer, encode_request};
use std::io::{BufRead, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SKIP_VARIABLE: &str = "OPENSEAT_SKIP_HOST_TESTS";
/// The program's socket, its configuration, and the name of its units, as
/// `scripts/host-tests.sh` made them.
const SOCKET_VARIABLE: &str = "OPENSEAT_PAM_HOST_SOCKET";
const CONFIG_VARIABLE: &str = "OPENSEAT_PAM_HOST_CONFIG";
const UNIT_VARIABLE: &str = "OPENSEAT_PAM_HOST_UNIT";
/// Set in CI only: one test makes /etc/shadow mode 0000 for one attempt.
const SHADOW_VARIABLE: &str = "OPENSEAT_TEST_SHADOW_MODE";
/// The client mode of this program: the socket to send standard input to.
const CLIENT_VARIABLE: &str = "OPENSEAT_PAM_TEST_CLIENT";
/// The holding mode: connect, say so, send nothing until standard input
/// closes.
const HOLD_VARIABLE: &str = "OPENSEAT_PAM_TEST_HOLD";

/// The password of every test account, made at random for each run by
/// `scripts/host-tests.sh` and given to `pam-accounts.sh` and to these
/// tests in this variable. Never printed, never written to a file.
const PASSWORD_VARIABLE: &str = "OPENSEAT_PAM_TEST_PASSWORD";
const ANSWER_MARK: &str = "OPENSEAT-PAM-ANSWER";
const HELD_MARK: &str = "OPENSEAT-PAM-HELD";

struct Host {
    socket: PathBuf,
    config: PathBuf,
    unit: String,
    hub_uid: u32,
    hub_gid: u32,
    password: String,
}

fn host() -> Option<Host> {
    if std::env::var_os(CLIENT_VARIABLE).is_some() || std::env::var_os(HOLD_VARIABLE).is_some() {
        // A child in client mode runs `client_mode` only.
        return None;
    }
    let Some(socket) = std::env::var_os(SOCKET_VARIABLE) else {
        if std::env::var(SKIP_VARIABLE).as_deref() == Ok("1") {
            eprintln!(
                "SKIPPED: a host test of openseat-pam did not run: this machine was not set up \
                 by scripts/host-tests.sh"
            );
            return None;
        }
        panic!(
            "the host tests of openseat-pam cannot run here: {SOCKET_VARIABLE} is not set. Run \
             `scripts/host-tests.sh`. Set {SKIP_VARIABLE}=1 only where a skipped security test \
             is acceptable and visible, as in the ordinary CI job"
        );
    };
    assert!(
        rustix::process::getuid().is_root(),
        "the host tests of openseat-pam run as root"
    );
    let hub = Nss
        .user("openseat")
        .unwrap()
        .expect("the user openseat exists");
    Some(Host {
        socket: socket.into(),
        config: std::env::var_os(CONFIG_VARIABLE)
            .expect("the configuration's path")
            .into(),
        unit: std::env::var(UNIT_VARIABLE).expect("the name of the units"),
        hub_uid: hub.uid,
        hub_gid: hub.gid,
        password: std::env::var(PASSWORD_VARIABLE)
            .ok()
            .filter(|p| p.len() >= 16)
            .unwrap_or_else(|| {
                panic!("{PASSWORD_VARIABLE} does not hold the test accounts' password")
            }),
    })
}

/// The client mode: sends standard input to the socket, reads to the
/// end, and prints the time after the last byte was sent and the answer.
/// In an ordinary run this test does nothing.
#[test]
fn client_mode() {
    if let Some(socket) = std::env::var_os(HOLD_VARIABLE) {
        let stream = UnixStream::connect(socket).expect("connect");
        println!("{HELD_MARK}");
        std::io::stdout().flush().unwrap();
        let _ = std::io::stdin().read_to_end(&mut Vec::new());
        drop(stream);
        return;
    }
    let Some(socket) = std::env::var_os(CLIENT_VARIABLE) else {
        return;
    };
    let mut request = Vec::new();
    std::io::stdin().read_to_end(&mut request).unwrap();
    let mut stream = UnixStream::connect(socket).expect("connect");
    // The program may close before everything is written, or reset.
    let _ = stream.write_all(&request);
    let sent = Instant::now();
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    let hex: String = answer.iter().map(|b| format!("{b:02x}")).collect();
    println!("{ANSWER_MARK} {} {hex}", sent.elapsed().as_millis());
}

fn child(uid: u32, gid: u32) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["client_mode", "--exact", "--nocapture", "--test-threads=1"])
        .env_remove(SOCKET_VARIABLE)
        .env_remove(PASSWORD_VARIABLE)
        .uid(uid)
        .gid(gid)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

/// Sends a request as the user `uid` and returns the answer (empty when
/// the connection was closed without one) and how long it took.
fn send_as(host: &Host, uid: u32, gid: u32, request: &[u8]) -> (Vec<u8>, Duration) {
    let mut child = child(uid, gid)
        .env(CLIENT_VARIABLE, &host.socket)
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(request).unwrap();
    let output = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text
        .lines()
        // The harness prints the test's name on the same line.
        .find_map(|l| l.split_once(ANSWER_MARK).map(|(_, rest)| rest))
        .unwrap_or_else(|| panic!("the client printed no answer: {text}"));
    let mut parts = line.split_whitespace();
    let millis: u64 = parts.next().unwrap().parse().unwrap();
    let hex = parts.next().unwrap_or("");
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect();
    (bytes, Duration::from_millis(millis))
}

fn request(user: &str, password: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    encode_request(
        &Request::Authenticate {
            user,
            password: password.as_bytes(),
            client_addr: "192.0.2.44",
        },
        &mut bytes,
    )
    .unwrap();
    bytes
}

fn ask(host: &Host, user: &str, password: &str) -> (Option<Answer>, Duration) {
    let (bytes, took) = send_as(host, host.hub_uid, host.hub_gid, &request(user, password));
    let answer = (!bytes.is_empty()).then(|| decode_answer(&bytes).expect("a valid answer"));
    (answer, took)
}

/// Replaces the program's configuration for one test, and puts the
/// original back at the end, also when the test fails.
struct ConfigGuard {
    path: PathBuf,
    original: String,
}

impl ConfigGuard {
    fn new(host: &Host, text: &str) -> Self {
        let original = std::fs::read_to_string(&host.config).unwrap();
        std::fs::write(&host.config, text).unwrap();
        Self {
            path: host.config.clone(),
            original,
        }
    }
}

impl Drop for ConfigGuard {
    fn drop(&mut self) {
        std::fs::write(&self.path, &self.original).unwrap();
    }
}

fn assert_refused(case: &str, answer: Option<Answer>, took: Duration) {
    assert_eq!(answer, Some(Answer::Refused), "{case}");
    let margin = Duration::from_millis(300);
    assert!(
        took >= REFUSAL_AFTER - margin && took <= REFUSAL_AFTER + margin,
        "{case}: refused after {took:?}, not at {REFUSAL_AFTER:?} ± {margin:?}"
    );
}

#[test]
fn a_member_with_the_right_password_is_accepted_with_its_groups() {
    let Some(host) = host() else { return };
    let entry = Nss.user("ostest-member").unwrap().expect("ostest-member");
    let (answer, took) = ask(&host, "ostest-member", host.password.as_str());
    let Some(Answer::Accepted(account)) = answer else {
        panic!("ostest-member was not accepted: {answer:?}");
    };
    assert_eq!((account.uid, account.gid), (entry.uid, entry.gid));
    assert_eq!(account.name, "ostest-member");
    let names: Vec<&str> = account.groups.iter().map(|g| g.name.as_str()).collect();
    assert!(names.contains(&"ostest-analysts"), "{names:?}");
    assert!(
        account.groups.iter().any(|g| g.gid == entry.gid),
        "the primary group is missing: {names:?}"
    );
    assert!(
        took >= Duration::from_millis(500) && took < Duration::from_secs(3),
        "accepted after {took:?}"
    );
}

#[test]
fn every_refusal_comes_at_the_fixed_time_after_the_request() {
    let Some(host) = host() else { return };
    let password = host.password.as_str();
    let cases: &[(&str, &str)] = &[
        ("ostest-member", "a-wrong-password"),
        ("ostest-no-such-account", password),
        ("ostest-outsider", password),
        ("ostest-locked", password),
        ("ostest-usermod-locked", password),
        ("ostest-expired", password),
        ("ostest-must-change", password),
        ("ostest-empty", ""),
        ("ostest-empty", password),
        ("ostest-nologin", password),
        ("ostest-system", password),
        ("ostest-high", password),
        ("ostest-directory", password),
        ("root", password),
    ];
    // Side by side: 14 connections, within the 16 of the socket.
    let results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = cases
            .iter()
            .map(|(user, password)| {
                let host = &host;
                scope.spawn(move || (*user, ask(host, user, password)))
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for (user, (answer, took)) in results {
        assert_refused(user, answer, took);
    }
}

#[test]
fn a_wide_max_uid_admits_directory_ids_and_still_refuses_homed() {
    let Some(host) = host() else { return };
    let original = std::fs::read_to_string(&host.config).unwrap();
    let _guard = ConfigGuard::new(&host, &format!("{original}\nmax_uid = 2147483647\n"));
    let (answer, _) = ask(&host, "ostest-directory", host.password.as_str());
    assert!(
        matches!(answer, Some(Answer::Accepted(_))),
        "ostest-directory: {answer:?}"
    );
    let (answer, took) = ask(&host, "ostest-high", host.password.as_str());
    assert_refused("ostest-high", answer, took);
}

#[test]
fn root_and_other_users_are_closed_without_an_answer() {
    let Some(host) = host() else { return };
    // Root, from this process.
    let mut stream = UnixStream::connect(&host.socket).unwrap();
    let started = Instant::now();
    let _ = stream.write_all(&request("ostest-member", host.password.as_str()));
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    assert!(answer.is_empty(), "root was answered: {answer:?}");
    assert!(started.elapsed() < Duration::from_secs(2));
    // Another user: nobody.
    let nobody = Nss.user("nobody").unwrap().expect("the user nobody");
    let (answer, took) = send_as(
        &host,
        nobody.uid,
        nobody.gid,
        &request("ostest-member", host.password.as_str()),
    );
    assert!(answer.is_empty(), "nobody was answered: {answer:?}");
    assert!(took < Duration::from_secs(2), "{took:?}");
}

/// The processes whose command line is `/bin/sleep 37`, the hanging
/// module's.
fn hanging_sleeps() -> Vec<u32> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let parts: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
        let program = parts.first().and_then(|p| p.rsplit(|b| *b == b'/').next());
        if program == Some(&b"sleep"[..]) && parts.get(1) == Some(&&b"37"[..]) {
            found.push(pid);
        }
    }
    found
}

#[test]
fn a_hanging_module_is_ended_with_its_children() {
    let Some(host) = host() else { return };
    let original = std::fs::read_to_string(&host.config).unwrap();
    let text = original.replace("\"openseat-test\"", "\"openseat-test-hang\"");
    assert_ne!(
        text, original,
        "the configuration names no service openseat-test"
    );
    let _guard = ConfigGuard::new(&host, &text);
    let (answer, took) = ask(&host, "ostest-member", host.password.as_str());
    assert!(answer.is_none(), "answered: {answer:?}");
    assert!(
        took >= Duration::from_secs(15) && took <= Duration::from_secs(26),
        "closed after {took:?}"
    );
    // The unit's control group is killed after the program: a moment.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !hanging_sleeps().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(
        hanging_sleeps(),
        Vec::<u32>::new(),
        "the module's child remains"
    );
}

/// A child that holds a connection open without sending anything.
fn hold(host: &Host) -> Child {
    let mut child = child(host.hub_uid, host.hub_gid)
        .env(HOLD_VARIABLE, &host.socket)
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut lines = std::io::BufReader::new(stdout).lines();
    loop {
        let line = lines.next().expect("the holder said nothing").unwrap();
        if line.contains(HELD_MARK) {
            break;
        }
    }
    child
}

fn running_instances(host: &Host) -> Vec<String> {
    let output = Command::new("systemctl")
        .args([
            "list-units",
            "--type=service",
            "--state=running",
            "--no-legend",
            "--plain",
        ])
        .arg(format!("{}@*", host.unit))
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|l| l.split_whitespace().next().map(str::to_owned))
        .collect()
}

#[test]
fn a_seventeenth_connection_is_closed_by_systemd_and_a_freed_place_is_used() {
    let Some(host) = host() else { return };
    // Each holder's program waits 5 seconds for a request; all that
    // follows happens within that time.
    let mut holders: Vec<Child> = (0..16).map(|_| hold(&host)).collect();
    let (answer, took) = send_as(
        &host,
        host.hub_uid,
        host.hub_gid,
        &request("ostest-member", "a-wrong-password"),
    );
    assert!(
        answer.is_empty(),
        "the seventeenth was answered: {answer:?}"
    );
    assert!(took < Duration::from_secs(1), "{took:?}: it was queued");
    // One holder lets go; its program sees the end of the request and exits.
    let mut first = holders.remove(0);
    drop(first.stdin.take());
    first.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while running_instances(&host).len() >= 16 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let (answer, took) = ask(&host, "ostest-member", "a-wrong-password");
    assert_refused("after a place was freed", answer, took);
    for mut holder in holders {
        drop(holder.stdin.take());
        let _ = holder.wait();
    }
}

#[test]
fn a_running_instance_has_the_restrictions_of_its_unit() {
    let Some(host) = host() else { return };
    let mut holder = hold(&host);
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut instances = running_instances(&host);
    while instances.is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        instances = running_instances(&host);
    }
    let unit = instances.first().expect("a running instance").clone();
    let output = Command::new("systemctl")
        .args(["show", &unit])
        .args([
            "-p",
            "CapabilityBoundingSet",
            "-p",
            "PrivateNetwork",
            "-p",
            "NoNewPrivileges",
            "-p",
            "ProtectSystem",
            "-p",
            "MainPID",
            "-p",
            "RuntimeMaxUSec",
            "-p",
            "KillMode",
            "-p",
            "TasksMax",
            "-p",
            "MemoryMax",
            "-p",
            "MemorySwapMax",
            "-p",
            "ProcSubset",
        ])
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&output.stdout).into_owned();
    let value = |key: &str| {
        shown
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{key}=")))
            .unwrap_or_else(|| panic!("{key} is not shown: {shown}"))
            .to_owned()
    };
    let mut caps: Vec<String> = value("CapabilityBoundingSet")
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    caps.sort();
    assert_eq!(caps, ["cap_audit_write", "cap_dac_read_search"], "{shown}");
    assert_eq!(value("PrivateNetwork"), "yes", "{shown}");
    assert_eq!(value("NoNewPrivileges"), "yes", "{shown}");
    assert_eq!(value("ProtectSystem"), "strict", "{shown}");
    assert_eq!(value("KillMode"), "control-group", "{shown}");
    assert_eq!(value("RuntimeMaxUSec"), "25s", "{shown}");
    assert_eq!(value("TasksMax"), "16", "{shown}");
    assert_eq!(value("MemoryMax"), (256u64 << 20).to_string(), "{shown}");
    assert_eq!(value("MemorySwapMax"), "0", "{shown}");
    assert_eq!(value("ProcSubset"), "pid", "{shown}");
    // What the kernel holds for the process itself.
    let pid = value("MainPID");
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let field = |key: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .map(|v| v.trim().to_owned())
            .unwrap_or_else(|| panic!("{key} is not in the status: {status}"))
    };
    // CAP_DAC_READ_SEARCH (2) and CAP_AUDIT_WRITE (29).
    assert_eq!(field("CapBnd:"), "0000000020000004", "{status}");
    assert_eq!(field("NoNewPrivs:"), "1", "{status}");
    // Not dumpable: /proc/<pid>/ files of the process belong to root, and
    // its core dumps are off.
    let limits = std::fs::read_to_string(format!("/proc/{pid}/limits")).unwrap();
    let core = limits
        .lines()
        .find(|l| l.starts_with("Max core file size"))
        .unwrap()
        .split_whitespace()
        .nth(4)
        .unwrap()
        .to_owned();
    assert_eq!(core, "0", "{limits}");
    // Its /run, as the process sees it: only what the unit binds there.
    let run = PathBuf::from(format!("/proc/{pid}/root/run"));
    let mut entries: Vec<String> = std::fs::read_dir(&run)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(entries, ["openseat-pam", "systemd"], "{run:?}");
    let mut pam_entries: Vec<String> = std::fs::read_dir(run.join("openseat-pam"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    pam_entries.sort();
    assert_eq!(pam_entries, ["u"], "the socket's directory is visible");
    for hidden in ["systemd/private", "dbus", "openseat-helper"] {
        assert!(
            std::fs::symlink_metadata(run.join(hidden)).is_err(),
            "/run/{hidden} is visible to the program"
        );
    }
    drop(holder.stdin.take());
    let _ = holder.wait();
}

#[test]
fn one_check_at_a_time_for_an_account() {
    let Some(host) = host() else { return };
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| ask(&host, "ostest-member", "a-wrong-password"));
        // Within the first check, which holds the account's lock until its
        // answer is written.
        std::thread::sleep(Duration::from_millis(1000));
        let second = scope.spawn(|| ask(&host, "ostest-member", host.password.as_str()));
        (first.join().unwrap(), second.join().unwrap())
    });
    assert_refused("the first", first.0, first.1);
    assert_refused("the right password during the first", second.0, second.1);
    // Afterwards the lock is free.
    let (answer, _) = ask(&host, "ostest-member", host.password.as_str());
    assert!(matches!(answer, Some(Answer::Accepted(_))), "{answer:?}");
}

#[test]
fn with_shadow_unreadable_by_mode_the_capability_still_reads_it() {
    let Some(host) = host() else { return };
    if std::env::var(SHADOW_VARIABLE).as_deref() != Ok("1") {
        eprintln!(
            "NOT RUN: /etc/shadow at mode 0000, as on Rocky. Set {SHADOW_VARIABLE}=1 on a test \
             host to run it; CI does"
        );
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    struct Restore(u32);
    impl Drop for Restore {
        fn drop(&mut self) {
            std::fs::set_permissions("/etc/shadow", std::fs::Permissions::from_mode(self.0))
                .unwrap();
        }
    }
    let mode = std::fs::metadata("/etc/shadow")
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    let _restore = Restore(mode);
    std::fs::set_permissions("/etc/shadow", std::fs::Permissions::from_mode(0o000)).unwrap();
    let (answer, _) = ask(&host, "ostest-member", host.password.as_str());
    assert!(
        matches!(answer, Some(Answer::Accepted(_))),
        "with /etc/shadow at 0000: {answer:?}"
    );
}

#[test]
fn the_journal_holds_pams_result_names_and_no_password() {
    let Some(host) = host() else { return };
    let probe = format!("Journal-Probe-{}", std::process::id());
    let (answer, _) = ask(&host, "ostest-member", &probe);
    assert_eq!(answer, Some(Answer::Refused));
    let (answer, _) = ask(&host, "ostest-member", host.password.as_str());
    assert!(matches!(answer, Some(Answer::Accepted(_))));
    let pattern = format!("{}@*", host.unit);
    let mut journal = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let output = Command::new("journalctl")
            .args(["--no-pager", "-o", "cat", "-u", &pattern])
            .output()
            .unwrap();
        journal = String::from_utf8_lossy(&output.stdout).into_owned();
        if journal.contains("AuthenticationError") && journal.contains("\"accepted\"") {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(journal.contains("AuthenticationError"), "{journal}");
    assert!(journal.contains("192.0.2.44"), "{journal}");
    assert!(!journal.contains(&probe), "the journal holds a password");
    assert!(
        !journal.contains(host.password.as_str()),
        "the journal holds a password"
    );
}
