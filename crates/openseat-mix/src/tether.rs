//! Runs `git` so that it can always be stopped, with all it started.
//!
//! `git fetch` starts other programs, and one that waits for a server does
//! not notice that its parent is gone. So `git` runs in a process group of
//! its own. The leader of the group is this program again ([`run`]), which
//! holds the end of a pipe: when the program that started it ends, however
//! that happens, the pipe closes and the leader ends the group. (The Hub
//! cancels a build on `process` by killing the group of the build's step,
//! which `git` is not in.)

use crate::budget::{self, Limits};
use crate::{Code, Failure};
use rustix::process::{Pid, Signal, getpgrp, getpid, kill_process_group};
use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// The command of this program that is the leader of `git`'s group.
pub const COMMAND: &str = "git";
/// The leader's status when `git` cannot be started.
pub const NOT_STARTED: i32 = 127;

/// How often the program is looked at, and how often its directory.
const LOOK: Duration = Duration::from_millis(20);
const MEASURE: Duration = Duration::from_secs(2);
/// How much of the end of what it writes is kept.
const MAX_OUTPUT: usize = 64 * 1024;

/// `openseat-mix git ARGS`: runs `git ARGS` and ends with its status. When
/// standard input closes, it ends its process group.
pub fn run(args: &[&OsStr]) -> ExitCode {
    let mut git = match Command::new("git").args(args).stdin(Stdio::null()).spawn() {
        Ok(git) => git,
        Err(e) => {
            eprintln!("cannot start `git`: {e}");
            return ExitCode::from(NOT_STARTED as u8);
        }
    };
    std::thread::spawn(|| {
        let _ = io::copy(&mut io::stdin(), &mut io::sink());
        // Started by hand, it may not be the leader; then the group is
        // somebody else's.
        if getpgrp() == getpid() {
            let _ = kill_process_group(getpid(), Signal::KILL);
        }
    });
    let code = git.wait().ok().and_then(|status| status.code());
    ExitCode::from(code.and_then(|c| u8::try_from(c).ok()).unwrap_or(1))
}

/// What a watched program may use.
pub struct Watch<'a> {
    pub until: Instant,
    /// The directory it writes, and the most that may hold.
    pub dir: &'a Path,
    pub limits: &'a Limits,
    pub stopped: &'a dyn Fn() -> bool,
    /// Names the package in messages.
    pub label: &'a str,
}

/// Runs `command` to its end, and returns its status and the end of what it
/// wrote to standard error. Past a limit, the whole process group is
/// killed and collected.
pub fn watch(mut command: Command, watch: &Watch<'_>) -> Result<(ExitStatus, String), Failure> {
    let failed = |e: io::Error| Failure::io("cannot run `git`", &e);
    let mut child = command
        .process_group(0)
        // Held until this function returns: `Child` keeps the writing end.
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(failed)?;
    let stderr = child.stderr.take();
    // Ends when the last process of the group has closed its end.
    let reader = std::thread::spawn(move || stderr.map(end_of).unwrap_or_default());
    let mut measured = Instant::now();
    let why = loop {
        if reader.is_finished()
            && let Some(status) = child.try_wait().map_err(failed)?
        {
            return Ok((status, reader.join().unwrap_or_default()));
        }
        if (watch.stopped)() {
            break budget::stopped();
        }
        if Instant::now() >= watch.until {
            break Failure::new(
                Code::RepositoryUnreachable,
                format!(
                    "{} was not fetched in time; its server is too slow",
                    watch.label
                ),
            );
        }
        if measured.elapsed() >= MEASURE {
            if let Err(why) = within(watch.dir, watch.limits, watch.label) {
                break why;
            }
            measured = Instant::now();
        }
        std::thread::sleep(LOOK);
    };
    end(&mut child);
    let _ = reader.join();
    Err(why)
}

fn end(child: &mut Child) {
    // Its id cannot be another's: it is not yet collected, or the group
    // still has the process that holds standard error.
    if let Some(group) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) {
        let _ = kill_process_group(group, Signal::KILL);
    }
    let _ = child.wait();
}

/// Refuses a directory that holds more than one package may, and returns
/// its files and directories and their size on disk.
pub fn within(dir: &Path, limits: &Limits, label: &str) -> Result<(u64, u64), Failure> {
    let (mut entries, mut bytes) = (0, 0);
    let mut dirs = vec![dir.to_owned()];
    let failed = |e: io::Error| Failure::io(&format!("cannot read the directory of {label}"), &e);
    // `git` may remove what was just listed.
    let gone = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
    while let Some(dir) = dirs.pop() {
        let list = match std::fs::read_dir(dir) {
            Err(e) if gone(&e) => continue,
            list => list.map_err(failed)?,
        };
        for entry in list {
            let entry = entry.map_err(failed)?;
            // Does not follow a link.
            let meta = match entry.metadata() {
                Err(e) if gone(&e) => continue,
                meta => meta.map_err(failed)?,
            };
            entries += 1;
            bytes += budget::on_disk(meta.len());
            limits.check(entries, bytes, label)?;
            if meta.is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    Ok((entries, bytes))
}

/// Reads to the end and keeps only the end: a server can make `git` write
/// without limit.
fn end_of(mut from: impl Read) -> String {
    let mut kept = Vec::new();
    let mut buffer = [0; 8 * 1024];
    while let Ok(n @ 1..) = from.read(&mut buffer) {
        kept.extend_from_slice(&buffer[..n]);
        if kept.len() > 2 * MAX_OUTPUT {
            kept.drain(..kept.len() - MAX_OUTPUT);
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::PACKAGE;

    /// Runs a shell with a child that would hold standard error for a
    /// minute, and returns how it ended and how long that took.
    fn shell(
        script: &str,
        time: Duration,
        unpacked: u64,
        stopped: bool,
    ) -> (Result<(ExitStatus, String), Failure>, Duration) {
        let dir = tempfile::tempdir().unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", script]).current_dir(dir.path());
        let started = Instant::now();
        let result = watch(
            command,
            &Watch {
                until: started + time,
                dir: dir.path(),
                limits: &Limits {
                    unpacked,
                    ..PACKAGE
                },
                stopped: &|| stopped,
                label: "`a`",
            },
        );
        (result, started.elapsed())
    }

    const MINUTE: Duration = Duration::from_secs(60);

    #[test]
    fn a_program_that_ends_gives_its_status_and_its_words() {
        let (result, _) = shell("echo why >&2; exit 3", MINUTE, 1 << 20, false);
        let (status, said) = result.unwrap();
        assert_eq!((status.code(), said.as_str()), (Some(3), "why\n"));
    }

    /// In each case `watch` returns only after the shell's own child has
    /// closed standard error, so the whole group is gone.
    #[test]
    fn a_program_past_a_limit_is_ended_with_its_children() {
        let slow = "sleep 60 & wait";
        let (result, took) = shell(slow, Duration::from_millis(200), 1 << 20, false);
        assert_eq!(result.unwrap_err().code, Code::RepositoryUnreachable);
        assert!(took < MINUTE / 3, "{took:?}");

        // The leader has ended; its child goes on.
        let (result, took) = shell("sleep 60 &", Duration::from_millis(200), 1 << 20, false);
        assert_eq!(result.unwrap_err().code, Code::RepositoryUnreachable);
        assert!(took < MINUTE / 3, "{took:?}");

        let (result, took) = shell(slow, MINUTE, 1 << 20, true);
        result.unwrap_err();
        assert!(took < MINUTE / 3, "{took:?}");

        let large = "head -c 2000000 /dev/zero > a; sleep 60 & wait";
        let (result, took) = shell(large, MINUTE, 1 << 20, false);
        let why = result.unwrap_err();
        assert!(why.message.contains("1 MiB"), "{why}");
        assert!(took < MINUTE / 3, "{took:?}");
    }
}
