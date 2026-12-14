//! Signals passed on, and descriptors closed, before a command starts
//! (C82).
//!
//! The shim is the first process of a container. The kernel drops a
//! signal sent to that process when it has no handler, so a `TERM` from
//! `podman stop` would never reach the workload. Instead the shim blocks
//! the signals of [`PASSED_ON`] as the first thing it does, before it
//! starts any thread, so that every thread has them blocked. A blocked
//! signal stays pending, even for the first process; one thread waits for
//! them (`sigwait`) and sends each to the workload's process group and its
//! first process; as the first process of a pid namespace, to every other
//! process of the namespace as well (`kill(-1, …)`), since a stop of the
//! container is meant for all of them, whatever group they are in.
//!
//! *   A signal that arrives before the command has started stays pending
//!     and is passed on as soon as it has started.
//! *   Each signal is passed on as it comes. A second `TERM` is passed on
//!     as a second `TERM`; the shim never turns a signal into `KILL`. The
//!     runtime's own `KILL` after its grace period ends the container.
//! *   The deadline sends its own `TERM` and, 5 s later, `KILL` to the
//!     same group, whatever signals were passed on before.
//! *   Once the command's first process has been reaped nothing is passed
//!     on: its group id could belong to another process by then. A signal
//!     after that is taken and dropped.
//!
//! The command does not inherit the blocked set: it is started through
//! [`unblocked`], which empties the mask before the command's `exec`.

use nix::sys::signal::{SigSet, Signal};
use std::ffi::{OsStr, OsString};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::{Arc, Mutex};

/// The signals passed on to the workload.
pub const PASSED_ON: [Signal; 6] = [
    Signal::SIGTERM,
    Signal::SIGINT,
    Signal::SIGHUP,
    Signal::SIGQUIT,
    Signal::SIGUSR1,
    Signal::SIGUSR2,
];

fn passed_on() -> SigSet {
    let mut set = SigSet::empty();
    for signal in PASSED_ON {
        set.add(signal);
    }
    set
}

/// Blocks the signals of [`PASSED_ON`] in this thread, and so in every
/// thread it starts afterwards. Call it before any thread is started.
pub fn block() -> nix::Result<()> {
    passed_on().thread_block()
}

/// The process group signals are sent to: set while the group's first
/// process has not been reaped. That process keeps the group's id from
/// being given to another, even when it has ended and is a zombie.
#[derive(Default)]
pub struct Group(Mutex<Option<i32>>);

impl Group {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<i32>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Signals go to the group led by `leader` from now on.
    pub fn set(&self, leader: i32) {
        *self.lock() = Some(leader);
    }

    /// No signal goes anywhere from now on. Call it before the leader is
    /// reaped.
    pub fn clear(&self) {
        *self.lock() = None;
    }

    /// Sends `signal` to the group and to its first process (which may
    /// have moved itself into another group), if there still is one; as
    /// the first process of a pid namespace, to every other process of
    /// the namespace too: a stop of the container is meant for all of
    /// them. The lock is held while it is sent, so that [`Group::clear`]
    /// waits for it.
    pub fn send(&self, signal: Signal) {
        let _ = self.send_checked(signal);
    }

    /// As [`Group::send`], and says each signal the system refused (`EPERM`
    /// from a profile that does not let processes of one container signal
    /// one another, C49), so that the launcher can report it. A process
    /// that is gone (`ESRCH`) is not a refusal.
    pub fn send_checked(&self, signal: Signal) -> Vec<Refused> {
        let mut refused = Vec::new();
        let group = self.lock();
        if let Some(leader) = *group {
            let pid = nix::unistd::Pid::from_raw(leader);
            note(
                &mut refused,
                signal,
                Target::Group,
                nix::sys::signal::killpg(pid, signal),
            );
            note(
                &mut refused,
                signal,
                Target::Leader,
                nix::sys::signal::kill(pid, signal),
            );
            if crate::sweep::is_init() {
                note(
                    &mut refused,
                    signal,
                    Target::Others,
                    nix::sys::signal::kill(nix::unistd::Pid::from_raw(-1), signal),
                );
            }
        }
        refused
    }
}

/// Whom a signal was sent to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// The workload's process group.
    Group,
    /// The workload's first process.
    Leader,
    /// Every other process of the container (the first process only), or
    /// a descendant found in `/proc` where it is not the first.
    Others,
}

impl Target {
    /// The word the launcher reports (`signal_refused`): the workload's
    /// group, or a child.
    pub fn as_str(&self) -> &'static str {
        match self {
            Target::Group => "group",
            Target::Leader | Target::Others => "child",
        }
    }
}

/// A signal the system refused, for the report of a refused signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused {
    pub signal: Signal,
    pub target: Target,
    pub errno: nix::errno::Errno,
}

/// Keeps a refusal: `EPERM` only. A process that is gone is not one, and
/// nothing else is something a profile does.
pub(crate) fn note(
    refused: &mut Vec<Refused>,
    signal: Signal,
    target: Target,
    result: nix::Result<()>,
) {
    if let Err(errno @ nix::errno::Errno::EPERM) = result {
        refused.push(Refused {
            signal,
            target,
            errno,
        });
    }
}

/// Starts the thread that waits for the signals of [`PASSED_ON`] and sends
/// each to `group`. Start it once the group is set: a signal that arrived
/// before stays pending until then.
pub fn pass_on(group: Arc<Group>) -> std::io::Result<()> {
    let set = passed_on();
    std::thread::Builder::new()
        .name("signals".to_owned())
        .spawn(move || {
            loop {
                match set.wait() {
                    Ok(signal) => group.send(signal),
                    // `sigwait` fails only for a set it cannot wait for;
                    // the signals stay blocked and pending.
                    Err(_) => return,
                }
            }
        })
        .map(drop)
}

/// As [`pass_on`], and hands each signal the system refused to send
/// (`EPERM`, C49) to `on_refused`, for the launcher's report.
pub fn pass_on_reporting<F>(group: Arc<Group>, on_refused: F) -> std::io::Result<()>
where
    F: Fn(Vec<Refused>) + Send + 'static,
{
    let set = passed_on();
    std::thread::Builder::new()
        .name("signals".to_owned())
        .spawn(move || {
            loop {
                match set.wait() {
                    Ok(signal) => {
                        let refused = group.send_checked(signal);
                        if !refused.is_empty() {
                            on_refused(refused);
                        }
                    }
                    Err(_) => return,
                }
            }
        })
        .map(drop)
}

/// Closes every descriptor above 2 that this process inherited, by
/// number. Call it first, before anything is opened: everything the shim
/// opens afterwards is close-on-exec, so that the command gets only
/// standard input, output and error. The numbers are read from
/// `/proc/self/fd`; the descriptor of that listing is closed before the
/// others are. Without `/proc`, every number below the hard limit of open
/// files is closed (a million calls for the usual limit).
pub fn close_inherited() {
    let listed: Option<Vec<i32>> = std::fs::read_dir("/proc/self/fd").ok().map(|dir| {
        dir.filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str()?.parse::<i32>().ok())
            .collect()
    });
    // The listing's own descriptor is closed here, when `dir` is dropped;
    // closing its number again fails with EBADF, which is ignored.
    match listed {
        Some(numbers) => {
            for fd in numbers.into_iter().filter(|fd| *fd > 2) {
                let _ = nix::unistd::close(fd);
            }
        }
        None => {
            // No descriptor can be at or above the hard limit of open
            // files, which the kernel caps (`fs.nr_open`).
            let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile)
                .maximum
                .unwrap_or(u64::from(u32::MAX));
            let limit = i32::try_from(limit).unwrap_or(i32::MAX);
            for fd in 3..limit {
                let _ = nix::unistd::close(fd);
            }
        }
    }
}

/// A command that runs `program` with no signal blocked. The standard
/// library does not empty the signal mask of a process it starts (the
/// mask is inherited across `fork` and `exec`), and setting it in the new
/// process before `exec` needs `unsafe`. So the shim starts itself in its
/// mode `start`, which empties its mask and then becomes `program` by
/// `exec`: the same process, so the same id and process group. A signal
/// sent to the group in between stays pending and is delivered once the
/// mask is empty.
pub fn unblocked(program: &OsStr) -> Command {
    unblocked_by("start", program)
}

/// As [`unblocked`], through the internal mode `mode` (the launcher's own
/// reports what the kernel answered when the program cannot be executed).
pub fn unblocked_by(mode: &str, program: &OsStr) -> Command {
    let me: OsString = if std::path::Path::new("/proc/self/exe").exists() {
        "/proc/self/exe".into()
    } else {
        std::env::args_os().next().unwrap_or_default()
    };
    let mut command = Command::new(me);
    command.arg(mode).arg("--").arg(program);
    command
}

/// The mode `start -- <program> <args...>`: see [`unblocked`]. It ends
/// only when `program` cannot be run: with 127 when it is not found, else
/// 126, as a shell does.
pub fn start(args: &[OsString]) -> u8 {
    let Some((program, rest)) = args.split_first().and_then(|(dashes, rest)| {
        if dashes == "--" {
            rest.split_first()
        } else {
            None
        }
    }) else {
        eprintln!("openseat-shim: `start` takes `-- <program> <args...>`");
        return 2;
    };
    if let Err(e) = SigSet::empty().thread_set_mask() {
        eprintln!("openseat-shim: cannot unblock the signals: {e}");
        return 126;
    }
    let e = Command::new(program).args(rest).exec();
    eprintln!(
        "openseat-shim: cannot run `{}`: {e}",
        program.to_string_lossy()
    );
    if e.kind() == std::io::ErrorKind::NotFound {
        127
    } else {
        126
    }
}
