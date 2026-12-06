//! When an instance is gone (C97 as amended by C134(1)): only on positive
//! evidence, and only from sources the kind has shown it can read.
//!
//! *   Podman reports it exited, stopped, or does not know it: gone, with
//!     Podman's exit code and its word on the memory kill.
//! *   conmon's process is gone: the Hub deletes the container with force,
//!     and counts the instance lost only once its scope is empty. Until
//!     then a writer may still be alive on the same data, and nothing is
//!     replaced.
//! *   An API that does not answer is never loss: the state is unknown,
//!     the call fails, and nothing is replaced.
//!
//! **The sources** ([`Sources`]). At its start the kind tests each source
//! against a live probe container ([`test_sources`]) and uses only those
//! that saw it:
//!
//! *   `proc`: conmon's entry under `/proc` (its name, owner and start
//!     time). Under `ProtectProc=invisible` or `hidepid` it is not there.
//! *   `signal`: `kill(pid, 0)`. `ESRCH` says no process has the pid;
//!     `EPERM` says one has. It works under `ProtectProc=` and `hidepid`;
//!     in another PID namespace it never sees the probe.
//! *   `cgroup`: the container's scope, at the path Podman reports
//!     (`State.CgroupPath`), which must lie below the cgroup the user's
//!     manager reports (`ControlGroup` of `user@<uid>.service`).
//!
//! An answer of "not found" or "not permitted" is unknown, never "gone"
//! or "empty". conmon is gone only when `/proc` shows another process (or
//! owner, or start time) at its pid, or when `kill(pid, 0)` answers
//! `ESRCH`. A scope is empty only when its `cgroup.events` reads
//! `populated 0`, or when the kind saw the scope at this path before and
//! now reads its parent directory without it: the kernel removes a cgroup
//! only once it is empty, and the parent's listing is a positive answer.
//!
//! The peer of the runtime's socket is the runtime user's manager (A10):
//! when its start time changes, the manager restarted, and every
//! container it held is gone with it; each is confirmed gone the same way
//! before it is replaced.

use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What `kill(pid, 0)` says of a process id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presence {
    /// A process has the id (`0` or `EPERM`).
    There,
    /// No process has it (`ESRCH`).
    NoSuch,
    /// Any other answer.
    Unknown,
}

/// The signal source: `kill(pid, 0)`. Given, so that tests need no
/// process of their own at the pid.
pub type Signal = Arc<dyn Fn(i32) -> Presence + Send + Sync>;

/// The host's `kill(pid, 0)`.
pub fn kill_zero() -> Signal {
    Arc::new(|pid| {
        if pid <= 0 {
            return Presence::Unknown;
        }
        let Some(pid) = rustix::process::Pid::from_raw(pid) else {
            return Presence::Unknown;
        };
        match rustix::process::test_kill_process(pid) {
            Ok(()) | Err(rustix::io::Errno::PERM) => Presence::There,
            Err(rustix::io::Errno::SRCH) => Presence::NoSuch,
            Err(_) => Presence::Unknown,
        }
    })
}

/// The sources of liveness the kind may use: those that saw a live probe.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sources {
    pub proc: bool,
    pub signal: bool,
    pub cgroup: bool,
}

impl Sources {
    /// Whether any source can tell conmon gone.
    pub fn conmon(&self) -> bool {
        self.proc || self.signal
    }

    pub fn none(&self) -> bool {
        !self.conmon() && !self.cgroup
    }

    /// The sources' names, for the log and the note.
    pub fn names(&self) -> String {
        let mut out = Vec::new();
        if self.proc {
            out.push("conmon's entry under /proc");
        }
        if self.signal {
            out.push("kill(pid, 0)");
        }
        if self.cgroup {
            out.push("the container's cgroup");
        }
        if out.is_empty() {
            "none".to_owned()
        } else {
            out.join(", ")
        }
    }
}

/// Why each source did not see the live probe, and which setting of the
/// Hub's unit hides it.
pub fn unseen_text(sources: &Sources, why: &[String]) -> String {
    let mut hidden = Vec::new();
    if !sources.proc {
        hidden.push(
            "conmon's entry under /proc (the Hub's unit's `ProtectProc=invisible`, or /proc \
             mounted with `hidepid`)",
        );
    }
    if !sources.signal {
        hidden.push("kill(pid, 0) (a PID namespace of the Hub's unit: `PrivatePIDs=`)");
    }
    if !sources.cgroup {
        hidden.push(
            "the container's cgroup (a cgroup namespace of the Hub's unit: \
             `ProtectControlGroups=private`, or /sys/fs/cgroup not readable)",
        );
    }
    let mut text = format!(
        "the Hub could not see a running probe container through {}",
        hidden.join(", nor ")
    );
    if !why.is_empty() {
        text.push_str(&format!(" ({})", why.join("; ")));
    }
    text.push_str(
        ". Without one of them no loss of an instance can be decided; the packaged \
         openseat-hub.service keeps the control groups readable and needs no drop-in that sets \
         ProtectProc=, PrivatePIDs= or ProtectControlGroups=private",
    );
    text
}

/// Whether `path`, a container's cgroup as Podman reports it, lies below
/// `manager`, the cgroup the runtime user's manager reports, and is a
/// plain path to a scope.
pub fn cgroup_below(path: &str, manager: &str) -> bool {
    let manager = manager.trim_end_matches('/');
    !manager.is_empty()
        && manager.starts_with('/')
        && path
            .strip_prefix(manager)
            .is_some_and(|rest| rest.starts_with('/'))
        && path.ends_with(".scope")
        && !path.split('/').any(|p| p == ".." || p == ".")
}

/// The directory of the cgroup `path` (as Podman reports it) below
/// `cgroup_root` (`/sys/fs/cgroup` on a host).
pub fn cgroup_dir(cgroup_root: &Path, path: &str) -> PathBuf {
    cgroup_root.join(path.trim_start_matches('/'))
}

/// What the kind knows of a scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// `populated 1`.
    Populated,
    /// `populated 0`, or removed (seen before; its parent read without it).
    Empty,
    /// Cannot be told.
    Unknown,
}

/// The state of the scope at `path` below `cgroup_root`. `seen` says that
/// the kind read this scope before, at this path: only then does its
/// absence from a parent that can be read mean it was removed.
pub fn scope_state(cgroup_root: &Path, path: &str, seen: bool) -> Scope {
    let dir = cgroup_dir(cgroup_root, path);
    match std::fs::read_to_string(dir.join("cgroup.events")) {
        Ok(text) => match text
            .lines()
            .find_map(|l| l.strip_prefix("populated "))
            .map(str::trim)
        {
            Some("0") => Scope::Empty,
            Some(_) => Scope::Populated,
            None => Scope::Unknown,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && seen => {
            let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
                return Scope::Unknown;
            };
            match std::fs::read_dir(parent) {
                Ok(entries) => {
                    let mut there = false;
                    for entry in entries {
                        match entry {
                            Ok(entry) if entry.file_name() == name => there = true,
                            Ok(_) => {}
                            Err(_) => return Scope::Unknown,
                        }
                    }
                    if there { Scope::Unknown } else { Scope::Empty }
                }
                Err(_) => Scope::Unknown,
            }
        }
        Err(_) => Scope::Unknown,
    }
}

/// The count of kills for memory in the cgroup at `path`
/// (`memory.events`, `oom_kill`), read by the Hub itself.
pub fn oom_kills(cgroup_root: &Path, path: &str) -> Option<u64> {
    let text = std::fs::read_to_string(cgroup_dir(cgroup_root, path).join("memory.events")).ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix("oom_kill "))
        .and_then(|v| v.trim().parse().ok())
}

/// What `/proc/<pid>` says of a process the kind relies on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seen {
    /// Clock ticks since boot.
    pub start_time: u64,
    pub uid: u32,
}

/// A process's start time and owner, from `proc_root/<pid>` (`/proc` on
/// a host) and its name. `None` when there is no such entry, when it
/// cannot be read, or when its name is not `comm`.
pub fn read_process(proc_root: &Path, pid: i64, comm: Option<&str>) -> Option<Seen> {
    use std::os::unix::fs::MetadataExt;
    if pid <= 0 {
        return None;
    }
    let dir = proc_root.join(pid.to_string());
    let stat = std::fs::read_to_string(dir.join("stat")).ok()?;
    let name = stat.get(stat.find('(')? + 1..stat.rfind(')')?)?;
    if comm.is_some_and(|c| c != name) {
        return None;
    }
    let parsed = crate::proc::parse_stat(&stat)?;
    let uid = std::fs::metadata(&dir).ok()?.uid();
    Some(Seen {
        start_time: parsed.start_time,
        uid,
    })
}

/// What the kind knows of conmon's process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conmon {
    /// There (by `/proc`: the runtime user's, with the start time first
    /// seen; by the signal: some process has the pid).
    Alive,
    /// Gone: no such process, another, or another start time.
    Gone,
    /// Cannot be told.
    Unknown,
}

/// conmon's state from its pid, the runtime user and the start time first
/// seen (`None` the first time: then it is recorded by the caller), using
/// only `sources`.
pub fn conmon(
    proc_root: &Path,
    signal: &Signal,
    sources: Sources,
    pid: i64,
    runtime_uid: u32,
    first: Option<u64>,
) -> (Conmon, Option<u64>) {
    if pid <= 0 {
        return (Conmon::Unknown, None);
    }
    if sources.proc {
        match read_process(proc_root, pid, Some("conmon")) {
            Some(seen) if seen.uid != runtime_uid => return (Conmon::Gone, None),
            Some(seen) if first.is_some_and(|f| f != seen.start_time) => {
                return (Conmon::Gone, None);
            }
            Some(seen) => return (Conmon::Alive, Some(seen.start_time)),
            None => {
                // Readable, and not conmon: another process has the pid.
                if read_process(proc_root, pid, None).is_some() {
                    return (Conmon::Gone, None);
                }
                // Not found, or not permitted: unknown here.
            }
        }
    }
    if sources.signal
        && let Ok(raw) = i32::try_from(pid)
    {
        return match signal(raw) {
            Presence::NoSuch => (Conmon::Gone, None),
            Presence::There => (Conmon::Alive, None),
            Presence::Unknown => (Conmon::Unknown, None),
        };
    }
    (Conmon::Unknown, None)
}

/// What a running probe container showed of each source: its conmon pid,
/// its cgroup as Podman reports it, and the manager's cgroup.
pub struct Probe<'a> {
    pub proc_root: &'a Path,
    pub cgroup_root: &'a Path,
    pub signal: &'a Signal,
    pub runtime_uid: u32,
    pub conmon_pid: Option<i64>,
    pub cgroup_path: Option<&'a str>,
    pub manager_cgroup: Option<&'a str>,
}

/// Tests each source against a live probe container (C134(1)): the
/// sources that saw it, and why each other did not.
pub fn test_sources(p: &Probe<'_>) -> (Sources, Vec<String>) {
    let mut why = Vec::new();
    let mut sources = Sources::default();
    match p.conmon_pid.filter(|pid| *pid > 0) {
        Some(pid) => {
            match read_process(p.proc_root, pid, Some("conmon")) {
                Some(seen) if seen.uid == p.runtime_uid => sources.proc = true,
                Some(seen) => why.push(format!(
                    "conmon's entry under /proc belongs to uid {}, not the runtime user",
                    seen.uid
                )),
                None => why.push("conmon's entry under /proc cannot be read".into()),
            }
            // Under a private pid namespace (`PrivatePIDs=`) the pid may
            // name another process where the Hub looks; signal 0 would then
            // pass here and later read every conmon gone (D1 of the second
            // review of 4.3-F). An entry of that pid with another name than
            // conmon's, visible as the Hub's own, rules the signal out.
            let other = read_process(p.proc_root, pid, None).is_some()
                && read_process(p.proc_root, pid, Some("conmon")).is_none();
            match i32::try_from(pid).map(|raw| (p.signal)(raw)) {
                Ok(Presence::There) if other => why.push(
                    "kill(pid, 0) of conmon answers, but another process than conmon has its pid \
                     where the Hub looks (a pid namespace of its own?)"
                        .into(),
                ),
                Ok(Presence::There) => sources.signal = true,
                Ok(other) => why.push(format!("kill(pid, 0) of conmon answers {other:?}")),
                Err(_) => why.push("conmon's pid is out of range".into()),
            }
        }
        None => why.push("Podman named no conmon pid for the running probe".into()),
    }
    match (p.cgroup_path, p.manager_cgroup) {
        (Some(path), Some(manager)) if cgroup_below(path, manager) => {
            if scope_state(p.cgroup_root, path, false) == Scope::Populated {
                sources.cgroup = true;
            } else {
                why.push(format!(
                    "the probe's cgroup {path} does not read `populated 1`"
                ));
            }
        }
        (Some(path), Some(manager)) => why.push(format!(
            "Podman reports the cgroup {path}, which is not below the user manager's {manager}"
        )),
        (None, _) => why.push("Podman reports no cgroup for the running probe".into()),
        (_, None) => why.push("the user manager's cgroup cannot be read".into()),
    }
    (sources, why)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    fn stat(dir: &Path, pid: i64, comm: &str, start: u64) {
        let d = dir.join(pid.to_string());
        std::fs::create_dir_all(&d).unwrap();
        let mut fields = vec!["S".to_owned()];
        fields.extend((0..18).map(|_| "0".to_owned()));
        fields.push(start.to_string());
        std::fs::write(
            d.join("stat"),
            format!("{pid} ({comm}) {}", fields.join(" ")),
        )
        .unwrap();
    }

    fn signal(answers: &[(i32, Presence)]) -> Signal {
        let map: Mutex<BTreeMap<i32, Presence>> = Mutex::new(answers.iter().copied().collect());
        Arc::new(move |pid| {
            map.lock()
                .unwrap()
                .get(&pid)
                .copied()
                .unwrap_or(Presence::NoSuch)
        })
    }

    #[test]
    fn conmon_is_gone_only_on_a_positive_answer() {
        let proc = tempfile::tempdir().unwrap();
        let me = rustix::process::geteuid().as_raw();
        let proc_only = Sources {
            proc: true,
            ..Sources::default()
        };
        let nobody = signal(&[]);
        stat(proc.path(), 10, "conmon", 500);
        let c = |pid, uid, first, sources| conmon(proc.path(), &nobody, sources, pid, uid, first);
        assert_eq!(c(10, me, None, proc_only), (Conmon::Alive, Some(500)));
        assert_eq!(c(10, me, Some(500), proc_only).0, Conmon::Alive);
        assert_eq!(c(10, me, Some(400), proc_only).0, Conmon::Gone);
        assert_eq!(c(10, me + 1, None, proc_only).0, Conmon::Gone);
        // Not found under /proc: unknown, never gone (C134(1)).
        assert_eq!(c(11, me, None, proc_only).0, Conmon::Unknown);
        stat(proc.path(), 12, "sleep", 500);
        assert_eq!(c(12, me, None, proc_only).0, Conmon::Gone);
        assert_eq!(c(0, me, None, proc_only).0, Conmon::Unknown);
        // With the signal: ESRCH is gone, EPERM is there.
        let both = Sources {
            proc: true,
            signal: true,
            cgroup: false,
        };
        let sig = signal(&[(13, Presence::There)]);
        let s = |pid| conmon(proc.path(), &sig, both, pid, me, None).0;
        assert_eq!(s(11), Conmon::Gone);
        assert_eq!(s(13), Conmon::Alive);
        // No source: unknown whatever is there.
        assert_eq!(
            conmon(proc.path(), &sig, Sources::default(), 11, me, None).0,
            Conmon::Unknown
        );
    }

    #[test]
    fn a_scope_is_empty_only_when_it_says_so_or_was_seen_and_is_removed() {
        let root = tempfile::tempdir().unwrap();
        let path = "/user.slice/user-991.slice/user@991.service/user.slice/libpod-abc.scope";
        let dir = cgroup_dir(root.path(), path);
        // Never seen and not there: unknown.
        assert_eq!(scope_state(root.path(), path, false), Scope::Unknown);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cgroup.events"), "populated 1\nfrozen 0\n").unwrap();
        assert_eq!(scope_state(root.path(), path, false), Scope::Populated);
        std::fs::write(dir.join("cgroup.events"), "populated 0\nfrozen 0\n").unwrap();
        assert_eq!(scope_state(root.path(), path, false), Scope::Empty);
        // Removed after it was seen, its parent read: empty.
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(scope_state(root.path(), path, true), Scope::Empty);
        assert_eq!(scope_state(root.path(), path, false), Scope::Unknown);
        // A parent that cannot be read: unknown.
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
        assert_eq!(scope_state(root.path(), path, true), Scope::Unknown);
    }

    #[test]
    fn a_cgroup_must_lie_below_the_managers() {
        let manager = "/user.slice/user-991.slice/user@991.service";
        assert!(cgroup_below(
            &format!("{manager}/user.slice/libpod-abc.scope"),
            manager
        ));
        assert!(!cgroup_below(
            "/user.slice/user-992.slice/user@992.service/user.slice/libpod-abc.scope",
            manager
        ));
        assert!(!cgroup_below(
            &format!("{manager}/../x/libpod-abc.scope"),
            manager
        ));
        assert!(!cgroup_below(&format!("{manager}/user.slice"), manager));
        assert!(!cgroup_below("/libpod-abc.scope", ""));
    }

    #[test]
    fn each_source_is_tested_against_the_live_probe() {
        let proc = tempfile::tempdir().unwrap();
        let cgroups = tempfile::tempdir().unwrap();
        let me = rustix::process::geteuid().as_raw();
        let manager = "/user.slice/user-1.slice/user@1.service";
        let path = format!("{manager}/user.slice/libpod-p.scope");
        let sig = signal(&[(20, Presence::There)]);
        let probe = |pid| Probe {
            proc_root: proc.path(),
            cgroup_root: cgroups.path(),
            signal: &sig,
            runtime_uid: me,
            conmon_pid: Some(pid),
            cgroup_path: Some(&path),
            manager_cgroup: Some(manager),
        };
        // Nothing seen: none, with each reason.
        let (none, why) = test_sources(&probe(21));
        assert!(none.none(), "{none:?}");
        assert_eq!(why.len(), 3, "{why:?}");
        assert!(unseen_text(&none, &why).contains("ProtectProc=invisible"));
        // Each source alone.
        assert_eq!(
            test_sources(&probe(20)).0,
            Sources {
                signal: true,
                ..Sources::default()
            }
        );
        stat(proc.path(), 21, "conmon", 1);
        let dir = cgroup_dir(cgroups.path(), &path);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cgroup.events"), "populated 1\n").unwrap();
        assert_eq!(
            test_sources(&probe(21)).0,
            Sources {
                proc: true,
                signal: false,
                cgroup: true
            }
        );
        // D1 of the second review of 4.3-F: where the Hub looks, another
        // process than conmon has the pid (a pid namespace of its own):
        // signal 0 is not taken. Mutation caught: the signal taken
        // whatever has the pid.
        stat(proc.path(), 20, "openseat-hub", 1);
        let (sources, why) = test_sources(&probe(20));
        assert!(!sources.signal, "{sources:?}");
        assert!(why.iter().any(|w| w.contains("another process")), "{why:?}");
    }

    #[test]
    fn the_memory_kills_are_read_from_the_cgroup() {
        let root = tempfile::tempdir().unwrap();
        let dir = cgroup_dir(root.path(), "/a.scope");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(oom_kills(root.path(), "/a.scope"), None);
        std::fs::write(dir.join("memory.events"), "low 0\noom 1\noom_kill 2\n").unwrap();
        assert_eq!(oom_kills(root.path(), "/a.scope"), Some(2));
    }
}
