//! Facts about processes on this host, read from `/proc`, and signals to
//! process groups.

use rustix::process::{Pid, Signal};

/// Whether the process a caller once started is still there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Liveness {
    Alive,
    /// Ended, and its parent has not collected the exit status yet.
    Zombie,
    /// Ended, or a different process now has the id.
    Gone,
}

pub(crate) struct Stat {
    pub state: char,
    /// Clock ticks since boot. With the process id it identifies a process:
    /// ids are reused, the pair is not.
    pub start_time: u64,
}

/// The state and start time of a process, from `/proc/<pid>/stat`.
pub(crate) fn read_stat(pid: i32) -> Option<Stat> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_stat(&text)
}

pub(crate) fn parse_stat(text: &str) -> Option<Stat> {
    // The second field is the command name in brackets and may itself
    // contain brackets and spaces; what follows the last `)` is regular.
    let rest = &text[text.rfind(')')? + 1..];
    let mut fields = rest.split_ascii_whitespace();
    let state = fields.next()?.chars().next()?;
    // The start time is field 22 of the line, so the 19th after the state.
    let start_time = fields.nth(18)?.parse().ok()?;
    Some(Stat { state, start_time })
}

pub(crate) fn liveness(pid: i32, start_time: u64) -> Liveness {
    match read_stat(pid) {
        Some(stat) if stat.start_time != start_time => Liveness::Gone,
        Some(stat) if matches!(stat.state, 'Z' | 'X') => Liveness::Zombie,
        Some(_) => Liveness::Alive,
        None => Liveness::Gone,
    }
}

/// Sends a signal to the process group led by `pid`. Ids that would mean
/// "every process" or init are refused.
pub(crate) fn signal_group(pid: i32, signal: Signal) {
    if pid <= 1 {
        return;
    }
    if let Some(pid) = Pid::from_raw(pid) {
        // The only failure of interest is "no such group", which is the
        // state being asked for.
        let _ = rustix::process::kill_process_group(pid, signal);
    }
}

/// Ends a process group when dropped, unless disarmed. Held while a child
/// runs, so that a cancelled caller leaves no process behind.
pub(crate) struct KillGroupOnDrop {
    pid: Option<i32>,
    /// The `HOME` of processes that end with the group, whatever group they
    /// are in.
    home: Option<String>,
}

impl KillGroupOnDrop {
    pub fn new(pid: Option<i32>) -> Self {
        Self { pid, home: None }
    }

    /// Also ends the processes that were started with this `HOME`, a
    /// directory that nothing else has as its own. It finds what left the
    /// group and kept the variable; a program that hides from it changes the
    /// variable, so it is tidiness and no protection.
    pub fn with_home(mut self, home: &str) -> Self {
        self.home = Some(home.to_owned());
        self
    }

    /// The process has been waited for; there is nothing left to end.
    pub fn disarm(&mut self) {
        self.pid = None;
    }

    pub fn kill_now(&self) {
        if let Some(pid) = self.pid {
            signal_group(pid, Signal::KILL);
            if let Some(home) = &self.home {
                kill_with_home(home);
            }
        }
    }
}

/// Ends every process of this user whose first variables had this `HOME`. A
/// process may start another while it is looked for: the look is repeated
/// until it finds none, a few times at most.
fn kill_with_home(home: &str) {
    let variable = format!("HOME={home}");
    let has_it = |pid: i32| {
        std::fs::read(format!("/proc/{pid}/environ"))
            .is_ok_and(|all| all.split(|b| *b == 0).any(|v| v == variable.as_bytes()))
    };
    for _ in 0..5 {
        let Ok(all) = std::fs::read_dir("/proc") else {
            return;
        };
        let mut found = false;
        for entry in all.flatten() {
            let Some(id) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            if id <= 1 || !has_it(id) {
                continue;
            }
            // The handle is of one process, and is looked at again: the id
            // cannot be another's by the time of the signal.
            let handle = Pid::from_raw(id).and_then(|pid| {
                rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).ok()
            });
            if let Some(handle) = handle
                && has_it(id)
            {
                found |= rustix::process::pidfd_send_signal(&handle, Signal::KILL).is_ok();
            }
        }
        if !found {
            return;
        }
    }
}

impl Drop for KillGroupOnDrop {
    fn drop(&mut self) {
        self.kill_now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_time_is_read_past_a_hostile_command_name() {
        let line = "4242 (evil) R 1 (x) S 99 0) S 1 4242 4242 0 -1 4194304 100 0 0 0 1 2 0 0 20 0 \
                    1 0 777123 1000000 200 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 1 0 0 \
                    0 0 0";
        let stat = parse_stat(line).unwrap();
        assert_eq!(stat.state, 'S');
        assert_eq!(stat.start_time, 777_123);
        assert!(parse_stat("garbage").is_none());
        assert!(parse_stat("1 (a) S 1 2").is_none());
    }

    #[test]
    fn this_process_is_alive_only_under_its_own_start_time() {
        let pid = i32::try_from(std::process::id()).unwrap();
        let stat = read_stat(pid).unwrap();
        assert_eq!(liveness(pid, stat.start_time), Liveness::Alive);
        // The same id with another start time is another process.
        assert_eq!(liveness(pid, stat.start_time + 1), Liveness::Gone);
    }

    #[test]
    fn a_process_that_left_the_group_ends_with_its_home() {
        use std::os::unix::process::CommandExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_str().unwrap();
        // Two leaders of their own groups: one with the home, one without.
        let start = |home: &str| {
            std::process::Command::new("sleep")
                .arg("60")
                .env("HOME", home)
                .process_group(0)
                .spawn()
                .unwrap()
        };
        let mut group = start("/nonexistent");
        let mut left = start(home);
        let mut other = start(&format!("{home}/other"));
        let pid = i32::try_from(group.id()).unwrap();
        KillGroupOnDrop::new(Some(pid)).with_home(home).kill_now();
        assert!(!group.wait().unwrap().success());
        assert!(!left.wait().unwrap().success());
        assert!(other.try_wait().unwrap().is_none());
        other.kill().unwrap();
        other.wait().unwrap();
    }

    #[test]
    fn the_process_group_of_init_is_never_signalled() {
        // Would be fatal for the test run if it were.
        signal_group(1, Signal::KILL);
        signal_group(0, Signal::KILL);
        signal_group(-1, Signal::KILL);
    }
}
