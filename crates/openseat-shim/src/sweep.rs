//! Ending every process the workload started, whatever process groups or
//! sessions it made (C80).
//!
//! What the shim can reach depends on where it runs:
//!
//! *   As the first process of a pid namespace (in a container): every
//!     other process of the namespace, with `kill(-1, …)`, which reaches
//!     all but the caller. Orphans become its children, so it reaps until
//!     it has no child left; then no other process of the namespace is
//!     left.
//! *   Anywhere else: it makes itself the reaper of its descendants, so
//!     that an orphan of the workload becomes its child, and signals every
//!     descendant it finds in `/proc` by their parents. In production the
//!     shim is always the first process (every container of the `podman`
//!     kind has a pid namespace of its own); this path is for the tests.
//!     The relay in a unit of the `systemd` backend is the helper's
//!     (`openseat-helper relay`), not this program, and the unit's control
//!     group ends what is left there. So that an id given to another
//!     process after one of the workload's ended is not signalled, each
//!     process is signalled through a descriptor of it (`pidfd`) and only
//!     while its start time is the one listed.

use nix::sys::signal::Signal;
use rustix::io::Errno;
use rustix::process::WaitOptions;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// Whether this process is the first of its pid namespace.
pub fn is_init() -> bool {
    rustix::process::getpid().as_raw_nonzero().get() == 1
}

/// Where the shim is not the first process: makes it the reaper of its
/// descendants.
pub fn become_reaper() {
    if !is_init() {
        let _ = rustix::process::set_child_subreaper(Some(rustix::process::getpid()));
    }
}

/// The fields of `/proc/<pid>/stat` after the name: `pid (name) state
/// ppid …`. The name may hold anything, so they are read after its last
/// `)`. Field 0 is the state, 1 the parent, 19 the start time (field 22
/// of proc(5)).
fn stat_fields(pid: i32) -> Option<Vec<String>> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    Some(
        stat.rsplit_once(')')?
            .1
            .split_whitespace()
            .map(str::to_owned)
            .collect(),
    )
}

/// When `pid` started, in clock ticks after boot: with its id, what
/// tells one process from a later one given the same id.
fn start_time(pid: i32) -> Option<u64> {
    stat_fields(pid)?.get(19)?.parse().ok()
}

/// The parent and the start time of every process.
fn processes() -> BTreeMap<i32, (i32, u64)> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return BTreeMap::new();
    };
    dir.filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
        .filter_map(|pid| {
            let fields = stat_fields(pid)?;
            let ppid = fields.get(1)?.parse().ok()?;
            let start = fields.get(19)?.parse().ok()?;
            Some((pid, (ppid, start)))
        })
        .collect()
}

/// Every descendant of this process, with its start time.
pub fn descendants() -> Vec<(i32, u64)> {
    let me = rustix::process::getpid().as_raw_nonzero().get();
    let processes = processes();
    let mut found = BTreeMap::new();
    let mut parents = BTreeSet::from([me]);
    loop {
        let before = found.len();
        for (pid, (ppid, start)) in &processes {
            if parents.contains(ppid) && !parents.contains(pid) {
                parents.insert(*pid);
                found.insert(*pid, *start);
            }
        }
        if found.len() == before {
            break;
        }
    }
    found.into_iter().collect()
}

/// Sends `signal` to `pid` only if it is still the process that started
/// at `start`. A descriptor of the process (`pidfd_open`) is taken
/// first, and the start time read after it: the descriptor then names
/// that process whatever happens to the id, so a process that ended, and
/// whose id went to another, is never signalled. On a kernel without
/// `pidfd_open` (before Linux 5.3) the start time is read just before
/// `kill`, which leaves the short time between the two.
///
/// The answer is `Ok(true)` when the signal was sent, `Ok(false)` when the
/// process was gone or another one, and the system's when it refused the
/// signal (`EPERM`, or `EACCES` as AppArmor answers, C49).
fn send_checked(pid: i32, start: u64, signal: Signal) -> nix::Result<bool> {
    let Some(id) = rustix::process::Pid::from_raw(pid) else {
        return Ok(false);
    };
    let Some(by_number) = rustix::process::Signal::from_named_raw(signal as i32) else {
        return Ok(false);
    };
    match rustix::process::pidfd_open(id, rustix::process::PidfdFlags::empty()) {
        Ok(pidfd) => {
            if start_time(pid) == Some(start) {
                return match rustix::process::pidfd_send_signal(&pidfd, by_number) {
                    Ok(()) => Ok(true),
                    Err(Errno::SRCH) => Ok(false),
                    Err(e) => Err(nix::errno::Errno::from_raw(e.raw_os_error())),
                };
            }
            Ok(false)
        }
        Err(Errno::NOSYS) => {
            if start_time(pid) == Some(start) {
                return match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), signal) {
                    Ok(()) => Ok(true),
                    Err(nix::errno::Errno::ESRCH) => Ok(false),
                    Err(e) => Err(e),
                };
            }
            Ok(false)
        }
        // Gone already.
        Err(_) => Ok(false),
    }
}

/// Sends `signal` to every process the shim can reach (see the module):
/// as the first process, every other process of the namespace; else
/// every descendant, each only while it is the process that was listed.
pub fn signal_all(signal: Signal) {
    if is_init() {
        let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(-1), signal);
    } else {
        for (pid, start) in descendants() {
            let _ = send_checked(pid, start, signal);
        }
    }
}

/// The launcher's send to what the group did not reach (stage 6), where
/// the shim is not the first process: each descendant that is not in the
/// group `except` is sent the signal once, only while it is the process that
/// was listed. As the first process nothing is sent here: the group's own
/// send is a `kill(-1)`. The answer says whether any send succeeded and each
/// refusal (`EPERM` or `EACCES`, C49).
pub fn signal_others_checked(signal: Signal, except: Option<i32>) -> crate::signals::Sent {
    use crate::signals::{Sent, Target, note};
    let mut sent = Sent::default();
    if is_init() {
        return sent;
    }
    for (pid, start) in descendants() {
        if except.is_some_and(|group| {
            pid == group
                || nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(pid)))
                    .is_ok_and(|g| g.as_raw() == group)
        }) {
            continue;
        }
        match send_checked(pid, start, signal) {
            Ok(true) => note(&mut sent, signal, Target::Others, Ok(())),
            Ok(false) => {}
            Err(e) => note(&mut sent, signal, Target::Others, Err(e)),
        }
    }
    sent
}

/// Reaps every child that has ended, without waiting. Returns whether a
/// child is left.
pub fn reap_ended() -> bool {
    loop {
        match rustix::process::wait(WaitOptions::NOHANG) {
            Ok(Some(_)) => {}
            Ok(None) => return true,
            Err(Errno::INTR) => {}
            Err(_) => return false,
        }
    }
}

/// Kills every process the shim can reach and reaps them, until none is
/// left: as the first process, until it has no child (then the namespace
/// holds no other process); else until it has no descendant. Gives up
/// after 10 s, which only a process the kernel cannot end (in
/// uninterruptible sleep) takes.
pub fn end_all() {
    let started = Instant::now();
    loop {
        signal_all(Signal::SIGKILL);
        let children_left = reap_ended();
        let done = if is_init() {
            !children_left
        } else {
            !children_left && descendants().is_empty()
        };
        if done || started.elapsed() > Duration::from_secs(10) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alive(pid: i32) -> bool {
        stat_fields(pid).is_some_and(|f| f.first().is_some_and(|state| state != "Z"))
    }

    /// S5 of the second review: a process listed with another start time
    /// (what an id given to a new process looks like) is not signalled.
    #[test]
    fn only_the_process_that_was_listed_is_signalled() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        let listed = descendants();
        let start = listed
            .iter()
            .find(|(p, _)| *p == pid)
            .map(|(_, start)| *start)
            .unwrap();
        assert_eq!(start_time(pid), Some(start));
        let _ = send_checked(pid, start.wrapping_add(1), Signal::SIGKILL);
        std::thread::sleep(Duration::from_millis(200));
        assert!(alive(pid), "a process of another start time was signalled");
        send_checked(pid, start, Signal::SIGKILL).unwrap();
        let status = child.wait().unwrap();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(9)
        );
    }
}
