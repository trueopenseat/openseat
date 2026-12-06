//! When an instance is gone (C97, amending C79): only on positive
//! evidence.
//!
//! *   Podman reports it exited, stopped, or does not know it: gone, with
//!     Podman's exit code and its word on the memory kill.
//! *   conmon's process is gone (no such pid, not conmon, not the runtime
//!     user's, or another start time than when it was first seen): the
//!     Hub deletes the container with force, and counts the instance lost
//!     only once its scope's `cgroup.events` reads `populated 0` or the
//!     scope is gone. Until then a writer may still be alive on the same
//!     data, and nothing is replaced.
//! *   An API that does not answer is never loss: the state is unknown,
//!     the call fails, and nothing is replaced.
//!
//! The peer of the runtime's socket is the runtime user's manager (A10):
//! when its start time changes, the manager restarted, and every
//! container it held is gone with it; each is confirmed gone the same way
//! before it is replaced.

use std::path::{Path, PathBuf};

/// The scope of a container under the runtime user's manager, below
/// `cgroup_root` (`/sys/fs/cgroup` on a host).
pub fn scope_events(cgroup_root: &Path, runtime_uid: u32, container: &str) -> PathBuf {
    cgroup_root
        .join("user.slice")
        .join(format!("user-{runtime_uid}.slice"))
        .join(format!("user@{runtime_uid}.service"))
        .join("user.slice")
        .join(format!("libpod-{container}.scope"))
        .join("cgroup.events")
}

/// Whether the scope still has a process: `Some(true)` populated,
/// `Some(false)` empty or gone, `None` when it cannot be read (then
/// nothing is decided).
pub fn scope_populated(events: &Path) -> Option<bool> {
    match std::fs::read_to_string(events) {
        Ok(text) => text
            .lines()
            .find_map(|l| l.strip_prefix("populated "))
            .map(|v| v.trim() != "0"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

/// What `/proc/<pid>` says of a process the kind relies on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seen {
    /// Clock ticks since boot.
    pub start_time: u64,
    pub uid: u32,
}

/// A process's start time and owner, from `proc_root/<pid>` (`/proc` on
/// a host) and its name. `None` when there is no such process, or when it
/// cannot be read (`hidepid`): the caller tells them apart by whether
/// `proc_root/<pid>` exists.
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
    /// There, the runtime user's, with the start time first seen.
    Alive,
    /// Gone: no such process, another, or another start time.
    Gone,
    /// Cannot be told (`/proc` hides it, or Podman named no pid).
    Unknown,
}

/// conmon's state from its pid, the runtime user and the start time first
/// seen (`None` the first time: then it is recorded by the caller).
pub fn conmon(
    proc_root: &Path,
    pid: i64,
    runtime_uid: u32,
    first: Option<u64>,
) -> (Conmon, Option<u64>) {
    if pid <= 0 {
        return (Conmon::Unknown, None);
    }
    match read_process(proc_root, pid, Some("conmon")) {
        Some(seen) if seen.uid != runtime_uid => (Conmon::Gone, None),
        Some(seen) if first.is_some_and(|f| f != seen.start_time) => (Conmon::Gone, None),
        Some(seen) => (Conmon::Alive, Some(seen.start_time)),
        None => {
            let there = proc_root.join(pid.to_string()).exists();
            let readable =
                std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).is_ok();
            if !there || readable {
                // No such process, or one that is not conmon.
                (Conmon::Gone, None)
            } else {
                (Conmon::Unknown, None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn conmon_is_gone_when_missing_renamed_or_restarted() {
        let proc = tempfile::tempdir().unwrap();
        let me = rustix::process::geteuid().as_raw();
        stat(proc.path(), 10, "conmon", 500);
        assert_eq!(
            conmon(proc.path(), 10, me, None),
            (Conmon::Alive, Some(500))
        );
        assert_eq!(conmon(proc.path(), 10, me, Some(500)).0, Conmon::Alive);
        assert_eq!(conmon(proc.path(), 10, me, Some(400)).0, Conmon::Gone);
        assert_eq!(conmon(proc.path(), 10, me + 1, None).0, Conmon::Gone);
        assert_eq!(conmon(proc.path(), 11, me, None).0, Conmon::Gone);
        stat(proc.path(), 12, "sleep", 500);
        assert_eq!(conmon(proc.path(), 12, me, None).0, Conmon::Gone);
        assert_eq!(conmon(proc.path(), 0, me, None).0, Conmon::Unknown);
    }

    #[test]
    fn a_scope_is_empty_when_its_events_say_so_or_it_is_gone() {
        let root = tempfile::tempdir().unwrap();
        let events = scope_events(root.path(), 991, "abc");
        assert!(events.ends_with(
            "user.slice/user-991.slice/user@991.service/user.slice/libpod-abc.scope/cgroup.events"
        ));
        assert_eq!(scope_populated(&events), Some(false));
        std::fs::create_dir_all(events.parent().unwrap()).unwrap();
        std::fs::write(&events, "populated 1\nfrozen 0\n").unwrap();
        assert_eq!(scope_populated(&events), Some(true));
        std::fs::write(&events, "populated 0\nfrozen 0\n").unwrap();
        assert_eq!(scope_populated(&events), Some(false));
    }
}
