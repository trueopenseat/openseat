//! The launcher under AppArmor (stage 6, piece 6.1-A2; C49, C53): a host
//! test. It needs a machine whose kernel has AppArmor, `apparmor_parser`,
//! root, `unshare` and `setpriv`; it loads the profile `openseat-content-1`
//! from `packaging/kubernetes/` and runs the launcher as the first process
//! of a pid namespace, as another user than root without capabilities, as
//! it is in a content pod.
//!
//! Without them the test FAILS, as every host test does: a security test
//! that is silently skipped looks like one that passed. Only where
//! `OPENSEAT_SKIP_HOST_TESTS=1` is set, as in the ordinary job, does it say
//! that it was skipped and why, and pass. Run it on the test machine with
//!
//! ```text
//! sudo --preserve-env cargo test -p openseat-shim --test host_launcher_apparmor
//! ```
//!
//! What it shows, under `openseat-content-1`:
//!
//! 1. a workload signals its own child;
//! 2. the launcher stops a workload that ignores `TERM` at its deadline and
//!    on a `stop` message, with no refused signal;
//! 3. a workload's `PTRACE_ATTACH` on PID 1 fails, and `/proc/1/environ`
//!    cannot be read;
//!
//! and under a profile that is the same text without the rules that let a
//! container's processes signal one another, after a control that shows that
//! the kernel mediates signals at all, that the launcher reports the refused signal on its socket (`EPERM`),
//! in `signal_refused` and in `stop_result`.
//!
//! The container's runtime may stack the label with `unconfined`
//! (`openseat-content-1//&unconfined`); each case runs under that label too
//! where the kernel lets a process take it, and says so when it does not.

mod common;

use common::*;
use openseat_shim::wire::{Frame, Stream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const SKIP_VARIABLE: &str = "OPENSEAT_SKIP_HOST_TESTS";
const PROFILE: &str = "openseat-content-1";
/// The same text under another name, without the rules for signals.
const PROFILE_WITHOUT_SIGNALS: &str = "openseat-content-test-nosignal";
/// The user the workload runs as: not root, as in a pod.
const UID: &str = "65534";

/// Why this machine cannot run the test, or `None` when it can.
fn missing() -> Option<String> {
    if !rustix::process::geteuid().is_root() {
        return Some("the test must run as root (it loads a profile)".to_owned());
    }
    if !Path::new("/sys/kernel/security/apparmor/profiles").exists() {
        return Some("AppArmor is not enabled in this kernel".to_owned());
    }
    if !Path::new("/sys/kernel/security/apparmor/features/signal").exists() {
        return Some(
            "the kernel's AppArmor does not mediate signals \
             (/sys/kernel/security/apparmor/features/signal is not there)"
                .to_owned(),
        );
    }
    for tool in ["apparmor_parser", "unshare", "setpriv"] {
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
    let can_pid_ns = Command::new("unshare")
        .args(["--pid", "--fork", "--mount-proc", "true"])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !can_pid_ns {
        return Some("a pid namespace cannot be made here".to_owned());
    }
    None
}

/// `true` when the test may go on. Where the machine cannot run it, the
/// test fails, unless the skip is asked for by name.
fn can_run(test: &str) -> bool {
    let Some(why) = missing() else {
        return true;
    };
    if std::env::var_os(SKIP_VARIABLE).is_some_and(|v| v == "1") {
        eprintln!("skipped: {test}: {why} ({SKIP_VARIABLE}=1)");
        return false;
    }
    panic!("{test}: {why}. Set {SKIP_VARIABLE}=1 to skip the host tests by name.");
}

/// The packaged profile's text.
fn profile_text() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../packaging/kubernetes/openseat-content-1.apparmor");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read the profile {}: {e}", path.display()))
}

/// Held by the test whose profiles are loaded. The kernel knows a profile by
/// its name, and every test loads the same names and removes them at its
/// end: a test that ended would take them from the others, whose launchers
/// could then not start.
static PROFILES: Mutex<()> = Mutex::new(());

/// The profile loaded for a test, and removed at its end.
struct Loaded {
    names: Vec<String>,
    _dir: tempfile::TempDir,
    /// Let go after the profiles are removed: a value's fields are dropped
    /// after its own `drop`.
    _alone: MutexGuard<'static, ()>,
}

fn parser(args: &[&str], file: &Path) -> std::process::Output {
    Command::new("apparmor_parser")
        .args(args)
        .arg(file)
        .output()
        .unwrap()
}

impl Loaded {
    /// Loads the packaged profile, and the same text without its two rules
    /// for signals under another name. Waits for the test that has them now.
    fn new() -> Loaded {
        // A test that failed has removed its profiles too.
        let alone = PROFILES.lock().unwrap_or_else(PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        let mut names = Vec::new();
        let text = profile_text();
        // Without the comments (the header says what the rules are) and
        // without the rules that let a container's processes signal one
        // another; the `abi` line stays, so that the variant is compiled
        // for the same features.
        let without: String = text
            .lines()
            .filter(|l| {
                let l = l.trim_start();
                !l.starts_with("signal (send,receive) peer=")
                    && !(l.starts_with('#') && !l.starts_with("#include"))
            })
            .map(|l| format!("{l}\n"))
            .collect::<String>()
            .replace(
                &format!("profile {PROFILE} "),
                &format!("profile {PROFILE_WITHOUT_SIGNALS} "),
            )
            .replace(
                &format!("peer={PROFILE},"),
                &format!("peer={PROFILE_WITHOUT_SIGNALS},"),
            );
        assert!(
            !without.contains("signal (send,receive)"),
            "the variant still has a rule for signals"
        );
        assert!(
            text.contains("signal (send,receive) peer=openseat-content-1,")
                && text.contains("signal (send,receive) peer=openseat-content-1//&unconfined,"),
            "the packaged profile lacks its rule for signals"
        );
        for (name, text) in [(PROFILE, text), (PROFILE_WITHOUT_SIGNALS, without)] {
            let file = dir.path().join(name);
            std::fs::write(&file, text).unwrap();
            let out = parser(&["-r"], &file);
            assert!(
                out.status.success(),
                "apparmor_parser cannot load {name}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            names.push(name.to_owned());
        }
        Loaded {
            names,
            _dir: dir,
            _alone: alone,
        }
    }
}

impl Drop for Loaded {
    fn drop(&mut self) {
        for name in &self.names {
            let file = self._dir.path().join(name);
            let _ = parser(&["-R"], &file);
        }
    }
}

/// The label a process under `profile` carries, as it is told to the kernel
/// for the next `exec`.
fn labels(profile: &str) -> Vec<String> {
    vec![profile.to_owned(), format!("{profile}//&unconfined")]
}

/// The command that runs `argv` as the first process of a new pid
/// namespace, as `UID` with no capability, under `label`: the label is set
/// for the next `exec`, and a failure to set it ends the command (a run that
/// went on unconfined would prove nothing).
fn confined(label: &str, argv: &[&std::ffi::OsStr]) -> Command {
    let mut c = Command::new("unshare");
    c.args(["--pid", "--fork", "--mount-proc", "--", "sh", "-c"])
        .arg(
            r#"p="$1"; shift
{ printf 'exec %s' "$p" > /proc/self/attr/apparmor/exec 2>/dev/null \
  || printf 'exec %s' "$p" > /proc/self/attr/exec; } 2>/dev/null || exit 97
exec "$@""#,
        )
        .arg("sh")
        .arg(label)
        .args([
            "setpriv",
            "--reuid",
            UID,
            "--regid",
            UID,
            "--clear-groups",
            "--inh-caps=-all",
            "--bounding-set=-all",
            "--no-new-privs",
        ])
        .args(argv);
    c.env_clear().env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    c
}

/// Whether a process can take `label`: what `/proc/self/attr/current` says
/// from inside it.
fn takes_label(label: &str) -> Option<String> {
    let out = confined(label, &["cat".as_ref(), "/proc/self/attr/current".as_ref()])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let said = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && said.starts_with(label)).then_some(said)
}

fn shim_argv<'a>(
    agent: &'a Agent,
    extra: &'a [&'a str],
    command: &'a [&'a str],
) -> Vec<&'a std::ffi::OsStr> {
    let mut v: Vec<&std::ffi::OsStr> = vec![SHIM.as_ref(), "exec".as_ref(), "--socket".as_ref()];
    v.push(agent.socket.as_os_str());
    v.extend(extra.iter().map(std::ffi::OsStr::new));
    v.push("--".as_ref());
    v.extend(command.iter().map(std::ffi::OsStr::new));
    v
}

/// The agent's directory and socket may be reached by the workload's user.
fn open_up(agent: &Agent) {
    use std::os::unix::fs::PermissionsExt;
    let dir = agent.socket.parent().unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&agent.socket, std::fs::Permissions::from_mode(0o666)).unwrap();
}

/// The shared directory for the files a workload writes, for the user.
fn shared() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    dir
}

fn launcher(label: &str, agent: &Agent, extra: &[&str], command: &[&str]) -> std::process::Child {
    open_up(agent);
    let mut c = confined(label, &shim_argv(agent, extra, command));
    c.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    c.spawn().unwrap()
}

fn kills(frames: &[Frame]) -> Vec<Frame> {
    frames
        .iter()
        .filter(|f| matches!(f, Frame::SignalRefused(_)))
        .cloned()
        .collect()
}

/// Every label the machine lets a process take, for `profile`; the ones it
/// does not are said.
fn available(profile: &str, test: &str) -> Vec<String> {
    let mut found = Vec::new();
    for label in labels(profile) {
        match takes_label(&label) {
            Some(seen) => {
                eprintln!("{test}: running under `{seen}`");
                found.push(label);
            }
            None => {
                eprintln!("{test}: this kernel does not let a process take `{label}`; not tried")
            }
        }
    }
    assert!(
        found.iter().any(|l| l == profile),
        "{test}: a process cannot take the profile `{profile}` itself: the profile is not \
         enforced here"
    );
    found
}

#[test]
fn under_the_profile_a_workload_signals_its_child_and_the_launcher_stops_it() {
    let test = "under_the_profile_a_workload_signals_its_child_and_the_launcher_stops_it";
    if !can_run(test) {
        return;
    }
    let _profiles = Loaded::new();
    for label in available(PROFILE, test) {
        // 1. A workload signals its own child, and waits for its end.
        let agent = Agent::new();
        let mut l = launcher(
            &label,
            &agent,
            &[],
            &[
                "/bin/sh",
                "-c",
                "sleep 100 & p=$!; kill $p; wait $p; echo status=$?",
            ],
        );
        let mut c = agent.accept();
        c.env(&[]);
        let frames = c.until_ended();
        let out = String::from_utf8(out_of(&frames, Stream::Output)).unwrap();
        assert_eq!(out.trim(), "status=143", "{label}: {out}");
        assert!(kills(&frames).is_empty(), "{label}: {frames:?}");
        wait_within(&mut l, SHORT);

        // 2a. The launcher stops a workload that ignores TERM at its deadline.
        let agent = Agent::new();
        let mut l = launcher(
            &label,
            &agent,
            &["--deadline", "2"],
            &["/bin/sh", "-c", "trap '' TERM; while :; do sleep 1; done"],
        );
        let mut c = agent.accept();
        c.env(&[]);
        let frames = c.until_ended();
        let e = ended(&frames);
        assert!(e.deadline && e.signal == Some(9), "{label}: {e:?}");
        assert!(
            kills(&frames).is_empty(),
            "{label}: a signal was refused at the deadline: {frames:?}"
        );
        wait_within(&mut l, SHORT);

        // 2b. And on a `stop` message.
        let agent = Agent::new();
        let dir = shared();
        let ready = dir.path().join("ready");
        let script = format!(
            "trap '' TERM; echo r > {}; while :; do sleep 1; done",
            ready.display()
        );
        let mut l = launcher(&label, &agent, &[], &["/bin/sh", "-c", &script]);
        let mut c = agent.accept();
        c.env(&[]);
        let started = Instant::now();
        while !ready.exists() {
            assert!(
                started.elapsed() < SHORT,
                "{label}: the workload did not start"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        c.send(&Frame::Stop { grace_ms: 500 });
        let Frame::StopResult(r) = c.until(|f| matches!(f, Frame::StopResult(_))) else {
            unreachable!()
        };
        assert!(
            r.term_sent && r.kill_sent && r.ended && r.refused.is_empty(),
            "{label}: {r:?}"
        );
        let frames = c.until_ended();
        assert_eq!(ended(&frames).signal, Some(9), "{label}");
        wait_within(&mut l, SHORT);
    }
}

#[test]
fn under_the_profile_a_workload_cannot_trace_pid_1_or_read_its_environment() {
    let test = "under_the_profile_a_workload_cannot_trace_pid_1_or_read_its_environment";
    if !can_run(test) {
        return;
    }
    let _profiles = Loaded::new();
    // `ptrace(PTRACE_ATTACH, 1)` from Perl, where `syscall` is by number.
    // Note on what this case shows: the launcher makes itself not dumpable,
    // and a process that is not dumpable cannot be attached to by one that
    // lacks CAP_SYS_PTRACE, so this attach is refused for that reason before
    // the profile's rule for tracing is asked. The case shows that the
    // launcher cannot be traced and read; the profile's rule for tracing is
    // checked by its text (`the_packaged_profile_widens_signals_only`).
    let number = match std::env::consts::ARCH {
        "x86_64" => 101,
        "aarch64" => 117,
        other => {
            eprintln!("{test}: no system call number for {other}; the trace is not tried");
            0
        }
    };
    for label in available(PROFILE, test) {
        let agent = Agent::new();
        let script = format!(
            "cat /proc/1/environ >/dev/null 2>&1 && echo environ=readable || echo environ=refused; \
             cat /proc/1/mem >/dev/null 2>&1 && echo mem=readable || echo mem=refused; \
             if [ {number} -ne 0 ]; then \
               perl -e 'my $r = syscall({number}, 16, 1, 0, 0); print \"attach=\", ($r == -1 ? \"refused\" : \"allowed\"), \"\\n\";'; \
             fi"
        );
        let mut l = launcher(&label, &agent, &[], &["/bin/sh", "-c", &script]);
        let mut c = agent.accept();
        c.env(&[]);
        let frames = c.until_ended();
        let out = String::from_utf8(out_of(&frames, Stream::Output)).unwrap();
        assert!(out.contains("environ=refused"), "{label}: {out}");
        assert!(out.contains("mem=refused"), "{label}: {out}");
        if number != 0 {
            assert!(out.contains("attach=refused"), "{label}: {out}");
        }
        wait_within(&mut l, SHORT);
    }
}

#[test]
fn under_a_profile_without_the_rule_for_signals_the_launcher_reports_the_refused_signal() {
    let test =
        "under_a_profile_without_the_rule_for_signals_the_launcher_reports_the_refused_signal";
    if !can_run(test) {
        return;
    }
    let _profiles = Loaded::new();
    // Only the stacked label, the one a pod runs under. `abstractions/base`
    // (included by the profile) allows a profile's own unstacked label to
    // signal itself (`signal peer=@{profile_name}`), whatever the profile's
    // rules say; that name does not match the stacked label, which is why
    // the widened rule exists. Under the unstacked label no refusal can be
    // shown.
    let stacked = format!("{PROFILE_WITHOUT_SIGNALS}//&unconfined");
    assert!(
        takes_label(&stacked).is_some(),
        "{test}: a process cannot take the stacked label `{stacked}` here, the label a pod runs \
         under, so the refusal cannot be shown (set {SKIP_VARIABLE}=1 to skip the host tests)"
    );
    for label in [stacked] {
        // The control: the profile does refuse a workload's signal to its
        // own child. If it does not, mediation of signals is not in force
        // on this machine and the case below would prove nothing.
        {
            let agent = Agent::new();
            // The child must end by itself: under this profile neither the
            // workload nor the launcher can signal it.
            let script = "sleep 3 & p=$!; if kill $p 2>/dev/null; then echo mediation=absent; \
                          else echo mediation=refused; fi; kill -9 $p 2>/dev/null; exit 0";
            let mut l = launcher(&label, &agent, &[], &["/bin/sh", "-c", script]);
            let mut c = agent.accept();
            c.env(&[]);
            let frames = c.until_ended();
            let out = String::from_utf8(out_of(&frames, Stream::Output)).unwrap();
            assert!(
                !out.contains("mediation=absent") && out.contains("mediation=refused"),
                "{label}: signal mediation is not enforced under {PROFILE_WITHOUT_SIGNALS} \
                 on this machine (a signal between the workload's own processes was not \
                 refused), so this test cannot show the launcher's report: {out}"
            );
            let _ = l.kill();
            wait_within(&mut l, SHORT);
        }
        let agent = Agent::new();
        let dir = shared();
        let pidfile = dir.path().join("pid");
        let script = format!(
            "trap '' TERM; echo $$ > {}; while :; do sleep 1; done",
            pidfile.display()
        );
        let mut l = launcher(&label, &agent, &[], &["/bin/sh", "-c", &script]);
        let mut c = agent.accept();
        c.env(&[]);
        let started = Instant::now();
        let workload: i32 = loop {
            if let Some(n) = std::fs::read_to_string(&pidfile)
                .ok()
                .and_then(|t| t.trim().parse().ok())
            {
                break n;
            }
            assert!(
                started.elapsed() < SHORT,
                "{label}: the workload did not start"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        c.send(&Frame::Stop { grace_ms: 500 });
        let Frame::StopResult(r) = c.until(|f| matches!(f, Frame::StopResult(_))) else {
            unreachable!()
        };
        // The cause is visible, and nothing ran on silently: the workload
        // was not ended, and the launcher said that it could not end it.
        assert!(!r.ended, "{label}: {r:?}");
        assert!(
            r.refused
                .iter()
                .any(|x| x.signal == "TERM" && (x.errno == "EPERM" || x.errno == "EACCES")),
            "{label}: {r:?}"
        );
        let reported: Vec<_> = c
            .seen
            .iter()
            .filter_map(|f| match f {
                Frame::SignalRefused(s) => Some(s.clone()),
                _ => None,
            })
            .collect();
        assert!(
            // As process 1 the launcher signals everything with kill(-1),
            // which it names "child"; otherwise the group comes first.
            reported.iter().any(|s| s.signal == "TERM"
                && (s.target == "group" || s.target == "child")
                && (s.errno == "EPERM" || s.errno == "EACCES")),
            "{label}: {reported:?}"
        );
        // The pod's deletion ends it, from outside the profile. The pid the
        // workload wrote is its pid in the launcher's namespace (`workload`
        // above), not here: find it by its command line, which names the
        // test's own pid file. The children it leaves (`sleep 1`) end by
        // themselves.
        let _ = workload;
        let marker = pidfile.display().to_string();
        for entry in std::fs::read_dir("/proc").unwrap().flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<i32>().ok())
            else {
                continue;
            };
            let Ok(cmd) = std::fs::read(entry.path().join("cmdline")) else {
                continue;
            };
            // Only the workload's shell: the launcher and the tools that
            // start it carry the same words in their arguments.
            if cmd.starts_with(b"/bin/sh\0")
                && String::from_utf8_lossy(&cmd).contains(&marker)
                && pid != std::process::id() as i32
                && let Some(p) = rustix::process::Pid::from_raw(pid)
            {
                rustix::process::kill_process(p, rustix::process::Signal::KILL).ok();
            }
        }
        let _ = c.until_ended();
        wait_within(&mut l, SHORT);
    }
}

/// containerd's default profile as `contrib/apparmor/template.go` of
/// containerd v2.0.4 renders it for the name `openseat-content-1`, with the
/// daemon's profile rendered as `unconfined` (the way containerd renders it
/// when its own process is unconfined) and without the optional rule for
/// RootlessKit. Empty lines and comments are not compared.
const CONTAINERD_V2_0_4: &str = r#"
#include <tunables/global>
profile openseat-content-1 flags=(attach_disconnected,mediate_deleted) {
  #include <abstractions/base>
  network,
  capability,
  file,
  umount,
  signal (receive) peer=unconfined,
  signal (receive) peer=runc,
  signal (receive) peer=crun,
  signal (receive) peer=unconfined,
  signal (send,receive) peer=openseat-content-1,
  deny @{PROC}/* w,
  deny @{PROC}/{[^1-9],[^1-9][^0-9],[^1-9s][^0-9y][^0-9s],[^1-9][^0-9][^0-9][^0-9]*}/** w,
  deny @{PROC}/sys/[^k]** w,
  deny @{PROC}/sys/kernel/{?,??,[^s][^h][^m]**} w,
  deny @{PROC}/sysrq-trigger rwklx,
  deny @{PROC}/mem rwklx,
  deny @{PROC}/kmem rwklx,
  deny @{PROC}/kcore rwklx,
  deny mount,
  deny /sys/[^f]*/** wklx,
  deny /sys/f[^s]*/** wklx,
  deny /sys/fs/[^c]*/** wklx,
  deny /sys/fs/c[^g]*/** wklx,
  deny /sys/fs/cg[^r]*/** wklx,
  deny /sys/firmware/** rwklx,
  deny /sys/devices/virtual/powercap/** rwklx,
  deny /sys/kernel/security/** rwklx,
  ptrace (trace,tracedby,read,readby) peer=openseat-content-1,
}
"#;

/// The rules of a profile text: trimmed, without trailing comments, empty
/// lines and comment lines.
fn rules_of(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.split(" # ").next().unwrap_or(l))
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty() && !(l.starts_with('#') && !l.starts_with("#include")))
        .collect()
}

/// The packaged text itself: containerd's, line by line, with exactly two
/// changes, named here: the `abi <abi/3.0>,` line and the one added rule for
/// signals (both labels); and no wider rule for tracing (C49).
/// Needs no AppArmor, so it runs everywhere.
#[test]
fn the_packaged_profile_widens_signals_only() {
    let text = profile_text();
    let mut rules = rules_of(&text);
    // The two changes, each exactly once; they are taken out and the rest
    // must be containerd's.
    for added in [
        "abi <abi/3.0>,",
        "signal (send,receive) peer=openseat-content-1//&unconfined,",
    ] {
        let at: Vec<usize> = rules
            .iter()
            .enumerate()
            .filter_map(|(i, l)| (l == added).then_some(i))
            .collect();
        assert_eq!(at.len(), 1, "`{added}` is there exactly once");
        rules.remove(at[0]);
    }
    // The rules runc's and crun's TERM and KILL need are kept.
    for rule in [
        "signal (receive) peer=runc,",
        "signal (receive) peer=crun,",
        "signal (receive) peer=unconfined,",
    ] {
        assert!(
            rules.iter().any(|l| l == rule),
            "the profile lacks `{rule}`"
        );
    }
    assert_eq!(
        rules,
        rules_of(CONTAINERD_V2_0_4),
        "the packaged profile differs from containerd's other than by the added rule"
    );
    // Tracing: one rule, for the unstacked label only.
    let ptrace: Vec<&String> = rules.iter().filter(|l| l.starts_with("ptrace")).collect();
    assert_eq!(
        ptrace,
        ["ptrace (trace,tracedby,read,readby) peer=openseat-content-1,"],
        "the rule for tracing is not widened"
    );
    for line in &rules {
        assert!(!line.contains("flags=(unconfined"), "{line}");
    }
    assert!(!text.contains("shareProcessNamespace"));
}
