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
//! *   Anywhere else (the relay in a unit of the `systemd` backend, the
//!     tests): it makes itself the reaper of its descendants, so that an
//!     orphan of the workload becomes its child, and signals every
//!     descendant it finds in `/proc` by their parents. A process found
//!     there can end and its id be given to another process before the
//!     signal is sent; the unit's own control group is what ends the rest
//!     there.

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

/// The parent of every process, from `/proc/<pid>/stat`.
fn parents() -> BTreeMap<i32, i32> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return BTreeMap::new();
    };
    dir.filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
        .filter_map(|pid| {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            // `pid (name) state ppid …`: the name may hold anything, so the
            // fields are read after its last `)`.
            let ppid = stat
                .rsplit_once(')')?
                .1
                .split_whitespace()
                .nth(1)?
                .parse()
                .ok()?;
            Some((pid, ppid))
        })
        .collect()
}

/// Every descendant of this process.
pub fn descendants() -> Vec<i32> {
    let me = rustix::process::getpid().as_raw_nonzero().get();
    let parents = parents();
    let mut found = BTreeSet::from([me]);
    loop {
        let before = found.len();
        for (pid, ppid) in &parents {
            if found.contains(ppid) {
                found.insert(*pid);
            }
        }
        if found.len() == before {
            break;
        }
    }
    found.remove(&me);
    found.into_iter().collect()
}

fn send(pid: i32, signal: Signal) {
    let _ = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), signal);
}

/// Sends `signal` to every process the shim can reach (see the module):
/// as the first process, every other process of the namespace; else
/// every descendant.
pub fn signal_all(signal: Signal) {
    if is_init() {
        send(-1, signal);
    } else {
        for pid in descendants() {
            send(pid, signal);
        }
    }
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
