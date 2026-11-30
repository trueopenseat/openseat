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
}

impl KillGroupOnDrop {
    pub fn new(pid: Option<i32>) -> Self {
        Self { pid }
    }

    /// The process has been waited for; there is nothing left to end.
    pub fn disarm(&mut self) {
        self.pid = None;
    }

    pub fn kill_now(&self) {
        if let Some(pid) = self.pid {
            signal_group(pid, Signal::KILL);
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
    fn the_process_group_of_init_is_never_signalled() {
        // Would be fatal for the test run if it were.
        signal_group(1, Signal::KILL);
        signal_group(0, Signal::KILL);
        signal_group(-1, Signal::KILL);
    }
}
