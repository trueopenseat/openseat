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
/// Printed by the client mode when the socket cannot be connected to,
/// with the error's number: the file system refused the user, which a
/// test may expect.
const NOT_CONNECTED_MARK: &str = "OPENSEAT-PAM-NOT-CONNECTED";
/// The program's name, which the kernel shows for its process once
/// systemd has executed it.
const PROGRAM: &str = "openseat-pam";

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
    // The user the tests' Hubs run as: `scripts/host-tests.sh` names it
    // (C156, `ostest-hub`); without a name, the installation's `openseat`.
    let hub_user =
        std::env::var("OPENSEAT_PAM_HOST_HUB_USER").unwrap_or_else(|_| "openseat".into());
    let hub = Nss
        .user(&hub_user)
        .unwrap()
        .unwrap_or_else(|| panic!("the user {hub_user} exists"));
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
/// A socket it cannot connect to is printed, not a failure: whether the
/// user may connect is what some tests look at.
/// In an ordinary run this test does nothing.
#[test]
fn client_mode() {
    fn not_connected(e: &std::io::Error) {
        println!(
            "{NOT_CONNECTED_MARK} {} {e}",
            e.raw_os_error().unwrap_or_default()
        );
    }
    if let Some(socket) = std::env::var_os(HOLD_VARIABLE) {
        let stream = match UnixStream::connect(socket) {
            Ok(stream) => stream,
            Err(e) => return not_connected(&e),
        };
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
    let mut stream = match UnixStream::connect(socket) {
        Ok(stream) => stream,
        Err(e) => return not_connected(&e),
    };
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
        .stderr(Stdio::piped());
    command
}

/// What a client in client mode got.
#[derive(Debug)]
enum Sent {
    /// The answer (empty when the connection was closed without one) and
    /// how long it took.
    Answered(Vec<u8>, Duration),
    /// The socket could not be connected to: the error's number and text.
    NotConnected { errno: i32, error: String },
}

/// Sends a request as the user `uid`.
fn try_send_as(host: &Host, uid: u32, gid: u32, request: &[u8]) -> Sent {
    let mut child = child(uid, gid)
        .env(CLIENT_VARIABLE, &host.socket)
        .spawn()
        .unwrap();
    // A client that failed at once has closed its end; what it printed
    // says why.
    let _ = child.stdin.take().unwrap().write_all(request);
    let output = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        // The harness prints the test's name on the same line.
        if let Some((_, rest)) = line.split_once(ANSWER_MARK) {
            let mut parts = rest.split_whitespace();
            let millis: u64 = parts.next().unwrap().parse().unwrap();
            let hex = parts.next().unwrap_or("");
            let bytes = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect();
            return Sent::Answered(bytes, Duration::from_millis(millis));
        }
        if let Some((_, rest)) = line.split_once(NOT_CONNECTED_MARK) {
            let rest = rest.trim_start();
            let (errno, error) = rest.split_once(' ').unwrap_or((rest, ""));
            return Sent::NotConnected {
                errno: errno.parse().unwrap_or_default(),
                error: error.to_owned(),
            };
        }
    }
    panic!(
        "the client, run as user {uid}, printed no answer ({}): {text}\nits standard error: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
        unit_journal(host, 40)
    );
}

/// Sends a request as the user `uid` and returns the answer (empty when
/// the connection was closed without one) and how long it took. The user
/// must be able to connect.
fn send_as(host: &Host, uid: u32, gid: u32, request: &[u8]) -> (Vec<u8>, Duration) {
    match try_send_as(host, uid, gid, request) {
        Sent::Answered(bytes, took) => (bytes, took),
        Sent::NotConnected { errno, error } => panic!(
            "the client, run as user {uid}, could not connect to {}: {error} (error {errno})\n{}",
            host.socket.display(),
            unit_journal(host, 40)
        ),
    }
}

/// The last lines that the instances of the program's unit wrote to the
/// journal: what the program decided, and what PAM's modules said. For the
/// message of a failure.
fn unit_journal(host: &Host, lines: u32) -> String {
    journal_of(&format!("{}@*", host.unit), lines)
}

fn journal_of(unit: &str, lines: u32) -> String {
    // The journal may not have the last lines yet.
    std::thread::sleep(Duration::from_millis(500));
    match Command::new("journalctl")
        .args([
            "--no-pager",
            "-o",
            "cat",
            "-n",
            &lines.to_string(),
            "-u",
            unit,
        ])
        .output()
    {
        Ok(output) => format!(
            "--- the journal of {unit}, the last {lines} lines:\n{}{}--- end of the journal",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
        Err(e) => format!("--- the journal of {unit} cannot be read: {e}"),
    }
}

/// Why an account the tests expect to be accepted may have been refused:
/// the journal of the program's units (its reason, and PAM's result code
/// and modules' messages), and what this host has for the account
/// database and PAM. Never the password, nor more of a hash than its
/// scheme.
fn acceptance_facts(host: &Host, user: &str) -> String {
    let mut facts = String::from("--- this host's account database and PAM:\n");
    match std::fs::read_to_string("/etc/nsswitch.conf") {
        Ok(text) => {
            for line in text.lines().filter(|l| {
                ["passwd:", "group:", "shadow:"]
                    .iter()
                    .any(|key| l.trim_start().starts_with(key))
            }) {
                facts.push_str(&format!("/etc/nsswitch.conf: {line}\n"));
            }
        }
        Err(e) => facts.push_str(&format!("/etc/nsswitch.conf: {e}\n")),
    }
    {
        use std::os::unix::fs::MetadataExt;
        match std::fs::metadata("/etc/shadow") {
            Ok(m) => facts.push_str(&format!(
                "/etc/shadow: mode {:o}, owner {}:{}\n",
                m.mode() & 0o7777,
                m.uid(),
                m.gid()
            )),
            Err(e) => facts.push_str(&format!("/etc/shadow: {e}\n")),
        }
    }
    let scheme = std::fs::read_to_string("/etc/shadow")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                let mut fields = line.split(':');
                (fields.next() == Some(user)).then(|| fields.next().unwrap_or("").to_owned())
            })
        })
        .map(|hash| match hash.strip_prefix('$') {
            Some(rest) => format!("${}$", rest.split('$').next().unwrap_or("")),
            None => format!("not a hash, begins {:?}", hash.chars().next()),
        })
        .unwrap_or_else(|| "no line in /etc/shadow".to_owned());
    facts.push_str(&format!("the hash scheme of {user}: {scheme}\n"));
    match std::fs::read_to_string("/sys/fs/selinux/enforce") {
        Ok(mode) => facts.push_str(&format!("SELinux: enforce = {}\n", mode.trim())),
        Err(_) => facts.push_str("SELinux: no /sys/fs/selinux/enforce\n"),
    }
    match Command::new("chage").args(["-l", user]).output() {
        Ok(output) => facts.push_str(&format!(
            "chage -l {user}:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )),
        Err(e) => facts.push_str(&format!("chage -l {user}: {e}\n")),
    }
    match Command::new("id").arg(user).output() {
        Ok(output) => facts.push_str(&format!(
            "id {user}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )),
        Err(e) => facts.push_str(&format!("id {user}: {e}\n")),
    }
    format!("{facts}{}\n{}", unit_journal(host, 60), helper_journal(20))
}

/// The last lines of pam_unix's helper `unix_chkpwd`, of any unit. Since
/// Linux-PAM 1.6, and on Rocky and RHEL 9 since pam-1.5.1-22, pam_unix
/// runs the helper for every account with a shadow entry, inside the
/// program's unit; the helper has often ended before the journal looks up
/// its unit, so its lines are not under the unit's name.
fn helper_journal(lines: u32) -> String {
    match Command::new("journalctl")
        .args([
            "--no-pager",
            "-o",
            "cat",
            "-n",
            &lines.to_string(),
            "SYSLOG_IDENTIFIER=unix_chkpwd",
        ])
        .output()
    {
        Ok(output) => format!(
            "--- the journal of unix_chkpwd, of any unit, the last {lines} lines:\n{}{}--- end of \
             the journal",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
        Err(e) => format!("--- the journal of unix_chkpwd cannot be read: {e}"),
    }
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
    // The program counts from the request it read; the test counts from
    // its connection, so the start of the unit is in the time measured.
    // Never earlier than the fixed time, and later only by that start,
    // which takes longer when many units start side by side.
    let early = Duration::from_millis(300);
    let late = Duration::from_millis(1000);
    assert!(
        took >= REFUSAL_AFTER - early && took <= REFUSAL_AFTER + late,
        "{case}: refused after {took:?}, not between {REFUSAL_AFTER:?} - {early:?} and + {late:?}"
    );
}

#[test]
fn a_member_with_the_right_password_is_accepted_with_its_groups() {
    let Some(host) = host() else { return };
    let entry = Nss.user("ostest-member").unwrap().expect("ostest-member");
    let (answer, took) = ask(&host, "ostest-member", host.password.as_str());
    let Some(Answer::Accepted(account)) = answer else {
        panic!(
            "ostest-member was not accepted: {answer:?}\n{}",
            acceptance_facts(&host, "ostest-member")
        );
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
        "ostest-directory: {answer:?}\n{}",
        acceptance_facts(&host, "ostest-directory")
    );
    let (answer, took) = ask(&host, "ostest-high", host.password.as_str());
    assert_refused("ostest-high", answer, took);
}

/// Opens the socket and its directory to every user for one test, and
/// puts their modes back at the end, also when the test fails.
struct OpenedToAll {
    paths: Vec<(PathBuf, u32)>,
}

impl OpenedToAll {
    fn new(host: &Host) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = host.socket.parent().expect("the socket's directory");
        let mut paths = Vec::new();
        // Others may enter the directory and write to the socket.
        for (path, mode) in [(dir, 0o755), (host.socket.as_path(), 0o666)] {
            let before = std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
            paths.push((path.to_owned(), before));
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        Self { paths }
    }
}

impl Drop for OpenedToAll {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        for (path, mode) in self.paths.iter().rev() {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(*mode)).unwrap();
        }
    }
}

/// The time now, as `journalctl --since` takes it: a second earlier,
/// so that a line of this second is not missed.
fn journal_now() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    format!("@{}", now.saturating_sub(1))
}

/// Waits until the journal of the program's units, since `since` (from
/// `journal_now`), holds `text`.
fn journal_shows(host: &Host, since: &str, text: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let output = Command::new("journalctl")
            .args(["--no-pager", "-o", "cat", "--since", since, "-u"])
            .arg(format!("{}@*", host.unit))
            .output()
            .unwrap();
        if String::from_utf8_lossy(&output.stdout).contains(text) {
            return true;
        }
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[test]
fn root_and_other_users_are_closed_without_an_answer() {
    let Some(host) = host() else { return };
    let since = journal_now();
    // Root, from this process: it may connect (root passes the socket's
    // mode); the program closes the connection.
    let mut stream = UnixStream::connect(&host.socket).unwrap();
    let started = Instant::now();
    let _ = stream.write_all(&request("ostest-member", host.password.as_str()));
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    assert!(answer.is_empty(), "root was answered: {answer:?}");
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(
        journal_shows(&host, &since, "the caller has user id 0;"),
        "the program did not log that it closed root's connection\n{}",
        unit_journal(&host, 40)
    );

    // Another user, nobody. With the modes of the package, the socket's
    // directory (root:openseat 0750) and the socket (openseat 0600) keep
    // it out before the program is started.
    let nobody = Nss.user("nobody").unwrap().expect("the user nobody");
    let refused = rustix::io::Errno::ACCESS.raw_os_error();
    match try_send_as(
        &host,
        nobody.uid,
        nobody.gid,
        &request("ostest-member", host.password.as_str()),
    ) {
        Sent::NotConnected { errno, error } => assert_eq!(
            errno, refused,
            "nobody could not connect, but not for want of permission: {error}"
        ),
        Sent::Answered(answer, took) => panic!(
            "nobody connected to the socket with the modes of the package (answer {answer:?} \
             after {took:?})\n{}",
            unit_journal(&host, 40)
        ),
    }

    // The program's own check, behind the file system's: with the socket
    // open to every user for this test, nobody connects, and the program
    // closes the connection without an answer.
    let opened = OpenedToAll::new(&host);
    let sent = try_send_as(
        &host,
        nobody.uid,
        nobody.gid,
        &request("ostest-member", host.password.as_str()),
    );
    drop(opened);
    let (answer, took) = match sent {
        Sent::Answered(answer, took) => (answer, took),
        Sent::NotConnected { errno, error } => {
            panic!("nobody could not connect with the socket open to all: {error} (error {errno})")
        }
    };
    assert!(answer.is_empty(), "nobody was answered: {answer:?}");
    assert!(took < Duration::from_secs(2), "{took:?}");
    assert!(
        journal_shows(
            &host,
            &since,
            &format!("the caller has user id {};", nobody.uid)
        ),
        "the program did not log that it closed nobody's connection\n{}",
        unit_journal(&host, 40)
    );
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
        assert!(
            !line.contains(NOT_CONNECTED_MARK),
            "the holder could not connect: {line}"
        );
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

/// The value of a field of /proc/<pid>/status, such as `CapEff:`.
fn status_field(status: &str, key: &str) -> Option<String> {
    status
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .map(|v| v.trim().to_owned())
}

/// The main process of an instance once it is the program, and its
/// /proc/<pid>/status.
///
/// systemd calls an instance `running` as soon as it has made the process.
/// Until that process has applied the unit's sandbox and executed the
/// program, it is systemd's own: named `(seat-pam)` (the end of the
/// program's name in brackets), as root with every capability. Its
/// status says nothing about the program's. So this waits until the
/// kernel names the process after the program and its executable is the
/// program.
fn program_process(unit: &str) -> (u32, String) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last = String::new();
    loop {
        let output = Command::new("systemctl")
            .args(["show", "--property=MainPID", "--value", unit])
            .output()
            .unwrap();
        let pid: u32 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap_or(0);
        if pid != 0 {
            // The status first: the name in it and the fields read with it
            // are of one moment; the program never changes its name.
            if let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
                let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
                let named = status_field(&status, "Name:").as_deref() == Some(PROGRAM);
                let executed = exe
                    .as_deref()
                    .and_then(|e| e.file_name())
                    .is_some_and(|name| name == PROGRAM);
                if named && executed {
                    return (pid, status);
                }
                last = format!("process {pid}, executable {exe:?}:\n{status}");
            }
        }
        if Instant::now() > deadline {
            let shown = Command::new("systemctl")
                .args(["status", "--no-pager", "--lines=0", unit])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();
            panic!(
                "the main process of {unit} did not become the program `{PROGRAM}` within 5 \
                 seconds; it was last seen as {last}\n{shown}\n{}",
                journal_of(unit, 40)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_running_instance_has_the_restrictions_of_its_unit() {
    let Some(host) = host() else { return };
    let mut holder = hold(&host);
    // systemd names the instance of an `Accept=yes` socket after the
    // connection's peer: `<number>-<peer's pid>-<peer's uid>` on older
    // systemd, `<number>-<number>-<peer's pid>_<its pidfd's id>-<peer's
    // uid>` on systemd 259. The name is systemd's, not the package's: this
    // is the holder's in either form. Where systemd cannot see the peer's pid
    // (another pid namespace), the name ends `-unknown`; then the one
    // running instance is the holder's.
    let suffix = format!("-{}.service", host.hub_uid);
    let peer_pid = holder.id().to_string();
    let holders = |unit: &str| {
        unit.strip_suffix(&suffix)
            .and_then(|rest| rest.rsplit('-').next())
            .and_then(|peer| peer.split('_').next())
            == Some(peer_pid.as_str())
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    let unit = loop {
        let instances = running_instances(&host);
        if let Some(unit) = instances.iter().find(|u| holders(u)) {
            break unit.clone();
        }
        if let [only] = instances.as_slice()
            && only.ends_with("-unknown.service")
        {
            eprintln!(
                "the instance's name does not say its peer; the one running is taken: {only}"
            );
            break only.clone();
        }
        assert!(
            Instant::now() < deadline,
            "no running instance is the holder's (peer {peer_pid}, uid {}): {instances:?}\n{}",
            host.hub_uid,
            unit_journal(&host, 40)
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    // What the kernel holds for the process itself, once it is the
    // program: read first, while the holder keeps it waiting.
    let (pid, status) = program_process(&unit);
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
    assert_eq!(value("MainPID"), pid.to_string(), "{shown}");
    let field = |key: &str| {
        status_field(&status, key).unwrap_or_else(|| panic!("{key} is not in the status: {status}"))
    };
    // The message of a failure below: the process and the unit's journal.
    let facts = format!("{status}\n{}", journal_of(&unit, 20));
    assert_eq!(field("Uid:"), "0\t0\t0\t0", "{facts}");
    // CAP_DAC_READ_SEARCH (2) and CAP_AUDIT_WRITE (29): the bounding set,
    // and, for root after the program was executed, the permitted and
    // effective sets too. Nothing inheritable, nothing ambient.
    for key in ["CapBnd:", "CapPrm:", "CapEff:"] {
        assert_eq!(field(key), "0000000020000004", "{key} {facts}");
    }
    for key in ["CapInh:", "CapAmb:"] {
        assert_eq!(field(key), "0000000000000000", "{key} {facts}");
    }
    assert_eq!(field("NoNewPrivs:"), "1", "{facts}");
    // A seccomp filter (SystemCallFilter=, MemoryDenyWriteExecute= and the
    // others): mode 2.
    assert_eq!(field("Seccomp:"), "2", "{facts}");
    assert_eq!(field("Umask:"), "0077", "{facts}");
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
    assert!(
        matches!(answer, Some(Answer::Accepted(_))),
        "afterwards: {answer:?}\n{}",
        acceptance_facts(&host, "ostest-member")
    );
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
        "with /etc/shadow at 0000: {answer:?}\n{}",
        acceptance_facts(&host, "ostest-member")
    );
}

#[test]
fn the_journal_holds_pams_result_names_and_no_password() {
    let Some(host) = host() else { return };
    let probe = format!("Journal-Probe-{}", std::process::id());
    let (answer, _) = ask(&host, "ostest-member", &probe);
    assert_eq!(answer, Some(Answer::Refused));
    let (answer, _) = ask(&host, "ostest-member", host.password.as_str());
    assert!(
        matches!(answer, Some(Answer::Accepted(_))),
        "{answer:?}\n{}",
        acceptance_facts(&host, "ostest-member")
    );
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
