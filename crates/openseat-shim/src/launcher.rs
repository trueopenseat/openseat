//! The launcher: `shim exec --socket <agent.sock> ...`, the first process
//! of a content pod's application container (stage 6, §2 "The launcher",
//! §4 "Messages", C26, C49, C53, C58).
//!
//! ```text
//! shim exec --socket <shared>/agent.sock [--agent-wait <secs>] [--deadline <secs>]
//!           [--watch <bytes>:<entries>:<dir>]... [--watch-every <ms>] -- <command...>
//! ```
//!
//! It is the same program as the `podman` kind's `exec` and shares its
//! signals, its sweep and its watch; it differs in where the environment
//! comes from and where the output goes: both pass over a socket to the
//! agent, which is in another container and another process namespace and so
//! cannot signal it. In this order:
//!
//! 1.  It makes itself not dumpable, so that the workload, a process of the
//!     same user, cannot trace it or read its memory (S4 C111).
//! 2.  It connects to the agent's socket, **once**, retrying while the agent
//!     has not yet bound it (up to `--agent-wait`, 300 s unless told), and
//!     sends `hello`. The agent accepts that one connection and closes
//!     every later one; a connection after the environment was handed over
//!     is refused (C53). The workload shares the socket's directory, so
//!     this is what keeps it from becoming "the launcher".
//! 3.  It waits for `env`, the one message that carries the environment. It
//!     keeps it only to give it to the workload.
//! 4.  It starts the workload in a process group of its own, with standard
//!     input from `/dev/null` and its output and errors in two pipes, as
//!     the `exec` mode does, through the same internal step that empties
//!     the signal mask. If the workload cannot be executed, the kernel's
//!     answer is passed on by name in `exec_failed` (`ENOEXEC` for a binary
//!     of another architecture, which stands for a wrong platform of the
//!     image, C58; `ENOENT`; `EACCES`) and the launcher ends. Two names
//!     are the launcher's own start faults, not faults of the image:
//!     `ESTART` (the start helper ended without a word before it executed
//!     the program) and `ESTARTTIMEOUT` (it did not answer in 60 s). Otherwise it
//!     sends `started` with the workload's process id.
//! 5.  It passes the workload's output to the agent as `out` frames, one
//!     byte for the stream and then the bytes, in the order they were read
//!     from each pipe. The agent writes the log (C30). If the socket goes
//!     away the launcher goes on, reads the pipes and drops what it reads, so
//!     that the workload is never held by a writer that cannot write; **it
//!     does not stop the workload by itself** (C53): the Hub, which sees the
//!     agent's container end, deletes the pod.
//!
//! While the workload runs, the launcher takes `stop` from the agent (the
//! agent's own deadline of C36 and a stop from the Hub use it): `TERM` to
//! the workload's group and, as at the launcher's own deadline,
//! `KILL` when `grace_ms` has passed. It answers `stop_result`: whether
//! `TERM` and `KILL` were sent, whether the workload ended, and the first
//! signal the system refused. A signal the system refuses (`EPERM`, or `EACCES`, which
//! AppArmor answers: the
//! AppArmor profile of the pod lacks the rule for signals among a
//! container's own processes, C49) is reported in `signal_refused` each time,
//! with the signal, the target and the error, so that the cause is visible
//! and the run is not silently left running. Its own deadline
//! (`--deadline`, S4 C111) and the watch of the trees (S4 C140(2)) work as in
//! `exec`.
//!
//! When the workload's first process has ended, every other process of the
//! container is killed and reaped, the output is read to its end, `ended` is
//! sent (the exit code or the signal, and whether the deadline ended it),
//! and the launcher exits with the workload's status: its exit status, or
//! 128 plus its signal. A launcher that ends ends the container with every
//! process in it.

use crate::exec::{GRACE, Options};
use crate::signals::{self, Group, Refused, Sent};
use crate::sweep;
use crate::watch::{self, Measured, TREE_LIMIT_STATUS};
use crate::wire;
use nix::sys::wait::{Id, WaitPidFlag, WaitStatus};
use rustix::process::{Pid, Signal, WaitOptions};
use std::ffi::{CString, OsString};
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How long the launcher waits for the agent to bind its socket.
pub const AGENT_WAIT: Duration = Duration::from_secs(300);

/// How often a connection that was refused is tried again while the agent
/// is not yet listening.
const CONNECT_EVERY: Duration = Duration::from_millis(50);

/// How long the workload's output may wait for room in the queue to the
/// agent. An agent that does not read holds the output no longer than this;
/// the output is then dropped and counted until the agent reads again. The
/// connection itself is kept: control frames still pass.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// The most output bytes in one `out` frame: a frame holds at most 64 KiB,
/// one byte of it for the stream.
pub const OUT_CHUNK: usize = 32 * 1024;

/// How long the launcher waits at its end for the output to be read to its
/// end, after every process of the container was killed.
const OUTPUT_END: Duration = Duration::from_secs(10);

/// How long after `KILL` a `stop` waits for the workload to be seen ended.
const KILL_WAIT: Duration = Duration::from_secs(2);

/// How long the start of the workload may take to answer.
const START_WAIT: Duration = Duration::from_secs(60);

/// The longest grace a `stop` may ask for: one hour. A longer grace is
/// capped to it, and the launcher says the capped value in its output (and
/// in its own log) when it does, so that a pod is not held longer than that
/// by one `stop`.
const MAX_STOP_GRACE: Duration = Duration::from_secs(3600);

/// The status of a workload that was stopped before it started: a `stop`
/// that comes before `env` is answered `stop_result{ended: true}` and then
/// `ended{code: 143}` (128 + TERM), the chosen mark of a stop that was
/// carried out before there was anything to stop; the frames have no field
/// that says more.
const STOPPED_BEFORE_START: u8 = 143;

/// The internal mode that starts the workload and reports what the kernel
/// answered when it cannot (see [`start_reporting`]).
pub const START_MODE: &str = "start-reporting";

// --------------------------------------------------------------------------
// What the agent's socket carries, as this program sees it.

/// How much output may wait to be written to the agent: eight frames.
const MAX_QUEUED_OUT: usize = 8 * OUT_CHUNK;

/// How long the end waits for the last frames to be written.
const DRAIN: Duration = Duration::from_secs(10);

/// What waits to be written, and how the writing goes.
#[derive(Default)]
struct Queue {
    /// The frames in the order they were made; a frame of control
    /// (`StopResult`, `SignalRefused`) is put before the first `out` frame
    /// that waits, and before no other frame.
    ordered: std::collections::VecDeque<wire::Frame>,
    /// Bytes of `Out` frames in `ordered`.
    out_bytes: usize,
    /// A write failed: nothing more is written, what comes is dropped.
    dead: bool,
    /// The output was dropped for lack of room and nothing has been
    /// written since: what comes is dropped at once.
    stalled: bool,
    /// Bytes dropped since the last line that said so.
    dropped: u64,
    /// The writer has nothing in hand.
    idle: bool,
}

/// The launcher's side of the socket. One thread writes, so that a slow
/// agent holds nothing but the output: the workload's output waits in a
/// bounded queue and, when the agent has not taken it for [`WRITE_TIMEOUT`],
/// is dropped and counted until the agent reads again (one line says how
/// much). A frame of control (`stop_result`, `signal_refused`) goes before
/// the output that waits, is never dropped, and never has a timeout: the
/// connection is closed for writing only when a write fails, and its reading
/// half is never closed, so a `stop` still arrives after any stall.
#[derive(Clone)]
struct Reporter {
    inner: Arc<ReporterInner>,
}

struct ReporterInner {
    queue: Mutex<Queue>,
    /// Told when the queue changes: to the writer (something to write) and
    /// to those that wait (room, or the queue empty).
    changed: Condvar,
    /// Bytes of output dropped in all.
    lost: std::sync::atomic::AtomicU64,
}

impl Reporter {
    fn new(socket: UnixStream) -> Reporter {
        let inner = Arc::new(ReporterInner {
            queue: Mutex::new(Queue {
                idle: true,
                ..Queue::default()
            }),
            changed: Condvar::new(),
            lost: std::sync::atomic::AtomicU64::new(0),
        });
        let writer = Arc::clone(&inner);
        let started = std::thread::Builder::new()
            .name("agent-writer".to_owned())
            .spawn(move || writer.write_all(socket));
        if started.is_err() {
            eprintln!("openseat-launcher: cannot start the thread that writes to the agent");
            inner.lock().dead = true;
        }
        Reporter { inner }
    }

    /// A frame that keeps its place among the others. Returns whether it
    /// was queued (not when the connection is dead).
    fn send(&self, frame: &wire::Frame) -> bool {
        let mut q = self.inner.lock();
        if q.dead {
            return false;
        }
        q.ordered.push_back(frame.clone());
        self.inner.changed.notify_all();
        true
    }

    /// A frame of control: written before the output that waits, and after
    /// every frame that is not output.
    fn send_priority(&self, frame: &wire::Frame) -> bool {
        let mut q = self.inner.lock();
        if q.dead {
            return false;
        }
        // Before the output that waits, never before another frame
        // (`hello`, `started`, `exec_failed` keep their place).
        let at = q
            .ordered
            .iter()
            .position(|f| matches!(f, wire::Frame::Out { .. }))
            .unwrap_or(q.ordered.len());
        q.ordered.insert(at, frame.clone());
        self.inner.changed.notify_all();
        true
    }

    /// One piece of the workload's output. It waits for room for up to
    /// [`WRITE_TIMEOUT`]; after that it is dropped and counted, and so is
    /// all that comes until the agent takes something again.
    fn out(&self, stream: wire::Stream, bytes: &[u8]) {
        for part in bytes.chunks(OUT_CHUNK) {
            let started = Instant::now();
            let mut q = self.inner.lock();
            loop {
                if q.dead || q.stalled {
                    q.dropped += part.len() as u64;
                    self.inner
                        .lost
                        .fetch_add(part.len() as u64, Ordering::Relaxed);
                    break;
                }
                if q.out_bytes + part.len() <= MAX_QUEUED_OUT {
                    q.out_bytes += part.len();
                    q.ordered.push_back(wire::Frame::Out {
                        stream,
                        data: part.to_vec(),
                    });
                    self.inner.changed.notify_all();
                    break;
                }
                let left = WRITE_TIMEOUT.saturating_sub(started.elapsed());
                if left.is_zero() {
                    q.stalled = true;
                    continue;
                }
                q = self
                    .inner
                    .changed
                    .wait_timeout(q, left)
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0;
            }
        }
    }

    /// A line of the launcher's own, to the container's output and, as the
    /// workload's error output, to the agent's log.
    fn say(&self, message: &str) {
        eprintln!("openseat-launcher: {message}");
        self.out(
            wire::Stream::Errors,
            format!("openseat-launcher: {message}\n").as_bytes(),
        );
    }

    /// Each signal the system refused, as `signal_refused` (C49).
    fn refused(&self, refused: &[Refused]) {
        for r in refused {
            eprintln!(
                "openseat-launcher: the signal {} to the workload's {} was refused: {} (the \
                 pod's AppArmor profile must allow signals among the container's own \
                 processes)",
                r.signal,
                r.target.as_str(),
                r.errno
            );
            self.send_priority(&wire::Frame::SignalRefused(wire::SignalRefused {
                signal: signal_name(r.signal),
                target: r.target.as_str().to_owned(),
                errno: errno_name(r.errno as i32),
            }));
        }
    }

    /// Waits until everything queued is written, the connection is dead, or
    /// `limit` has passed.
    fn drain(&self, limit: Duration) {
        let until = Instant::now() + limit;
        let mut q = self.inner.lock();
        while !q.dead && !(q.ordered.is_empty() && q.idle) {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            q = self
                .inner
                .changed
                .wait_timeout(q, left)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
    }
}

impl ReporterInner {
    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The writer thread: one frame at a time, the frames of control first.
    /// A write that fails ends the connection for writing, and the reading
    /// half is left alone.
    fn write_all(&self, mut socket: UnixStream) {
        loop {
            let frame = {
                let mut q = self.lock();
                loop {
                    if q.dead {
                        return;
                    }
                    if let Some(f) = q.ordered.pop_front() {
                        q.idle = false;
                        break f;
                    }
                    q.idle = true;
                    self.changed.notify_all();
                    q = self
                        .changed
                        .wait(q)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            };
            let result = wire::write_frame(&mut socket, &frame);
            let mut q = self.lock();
            if let wire::Frame::Out { data, .. } = &frame {
                q.out_bytes = q.out_bytes.saturating_sub(data.len());
            }
            if result.is_err() {
                // A frame may have been cut: nothing more can be written.
                q.dead = true;
                let _ = socket.shutdown(std::net::Shutdown::Write);
                self.changed.notify_all();
                return;
            }
            if q.stalled || q.dropped > 0 {
                // The agent reads again. One line says what was lost.
                q.stalled = false;
                let dropped = std::mem::take(&mut q.dropped);
                if dropped > 0 {
                    let line = format!(
                        "openseat-launcher: {dropped} bytes of output were dropped while the \
                         agent did not read\n"
                    );
                    eprint!("{line}");
                    // Counted as the output it is: it is taken off the
                    // count when written, as every `out` frame is.
                    q.out_bytes += line.len();
                    q.ordered.push_back(wire::Frame::Out {
                        stream: wire::Stream::Errors,
                        data: line.into_bytes(),
                    });
                }
            }
            self.changed.notify_all();
        }
    }
}

/// A signal's name without `SIG`: `TERM`, `KILL`.
fn signal_name(signal: nix::sys::signal::Signal) -> String {
    let name = signal.as_str();
    name.strip_prefix("SIG").unwrap_or(name).to_owned()
}

/// The name of an error number, for the few that matter to a launcher; any
/// other is `E<number>`.
pub fn errno_name(raw: i32) -> String {
    use rustix::io::Errno;
    let known: [(Errno, &str); 17] = [
        (Errno::PERM, "EPERM"),
        (Errno::NOENT, "ENOENT"),
        (Errno::IO, "EIO"),
        (Errno::TOOBIG, "E2BIG"),
        (Errno::NOEXEC, "ENOEXEC"),
        (Errno::AGAIN, "EAGAIN"),
        (Errno::NOMEM, "ENOMEM"),
        (Errno::ACCESS, "EACCES"),
        (Errno::NOTDIR, "ENOTDIR"),
        (Errno::ISDIR, "EISDIR"),
        (Errno::INVAL, "EINVAL"),
        (Errno::NFILE, "ENFILE"),
        (Errno::MFILE, "EMFILE"),
        (Errno::TXTBSY, "ETXTBSY"),
        (Errno::NAMETOOLONG, "ENAMETOOLONG"),
        (Errno::LOOP, "ELOOP"),
        (Errno::NOSYS, "ENOSYS"),
    ];
    known
        .iter()
        .find(|(e, _)| e.raw_os_error() == raw)
        .map_or_else(|| format!("E{raw}"), |(_, name)| (*name).to_owned())
}

// --------------------------------------------------------------------------
// The internal mode that starts the workload.

/// The mode `start-reporting -- <program> <args...>`: as `signals::start`,
/// it empties the signal mask and becomes the program, but it also tells the
/// launcher what the kernel answered when it cannot. The launcher gave it a
/// socket as standard input; the program is started with `/dev/null` there.
/// Before that, a copy of the socket is made that closes by itself when the
/// program is executed. The helper writes the line `start` to the copy just
/// before the program is executed, and the launcher takes the end of the
/// socket after that line as the program started. A failure, the helper's own
/// before the program or the kernel's answer to it, is written as the line
/// `fail <ERRNO>`; an end without the line `start` (the helper died) is a
/// failure too, and so is no answer at all (the launcher's timeout).
///
/// The program is searched in `PATH` and executed with `execve`, so that
/// the answer is the kernel's alone: the C library's `execvp` may run a file
/// the kernel refused (`ENOEXEC`) as a script of the shell, which would hide
/// a binary of another architecture.
pub fn start_reporting(args: &[OsString]) -> u8 {
    let Some((program, rest)) = args.split_first().and_then(|(dashes, rest)| {
        if dashes == "--" {
            rest.split_first()
        } else {
            None
        }
    }) else {
        eprintln!("openseat-shim: `{START_MODE}` takes `-- <program> <args...>`");
        return 2;
    };
    let report = match rustix::io::fcntl_dupfd_cloexec(rustix::stdio::stdin(), 3) {
        Ok(report) => report,
        Err(e) => {
            // Nothing can be said to the launcher: it reads the end of the
            // channel without a word as a failed start.
            eprintln!("openseat-shim: cannot keep the report channel: {e}");
            return 126;
        }
    };
    let mut report = std::fs::File::from(report);
    let mut fail = |what: &str, e: rustix::io::Errno| -> u8 {
        eprintln!("openseat-shim: {what}: {e}");
        let _ = writeln!(report, "fail {}", errno_name(e.raw_os_error()));
        126
    };
    let null = match rustix::fs::open(
        "/dev/null",
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    ) {
        Ok(null) => null,
        Err(e) => return fail("cannot open /dev/null", e),
    };
    if let Err(e) = rustix::stdio::dup2_stdin(&null) {
        return fail("cannot give the command /dev/null", e);
    }
    drop(null);
    if let Err(e) = nix::sys::signal::SigSet::empty().thread_set_mask() {
        return fail(
            "cannot unblock the signals",
            rustix::io::Errno::from_raw_os_error(e as i32),
        );
    }
    let _ = report.write_all(b"start\n");
    let errno = exec_searching(program, rest);
    let _ = writeln!(report, "fail {}", errno_name(errno as i32));
    drop(report);
    if errno == nix::errno::Errno::ENOENT {
        127
    } else {
        126
    }
}

/// `execve` of `program`, searched in `PATH` as `execvp` does when it holds
/// no `/`. Returns the error of the last attempt: `EACCES` from a directory
/// is remembered and reported if nothing else is found, `ENOENT` otherwise.
fn exec_searching(program: &std::ffi::OsStr, rest: &[OsString]) -> nix::errno::Errno {
    use nix::errno::Errno;
    let mut argv: Vec<CString> = Vec::with_capacity(rest.len() + 1);
    for arg in std::iter::once(program).chain(rest.iter().map(OsString::as_os_str)) {
        match CString::new(arg.as_bytes()) {
            Ok(arg) => argv.push(arg),
            Err(_) => return Errno::EINVAL,
        }
    }
    let env: Vec<CString> = std::env::vars_os()
        .filter_map(|(name, value)| {
            let mut entry = name.into_vec();
            entry.push(b'=');
            entry.extend(value.into_vec());
            CString::new(entry).ok()
        })
        .collect();
    let candidates: Vec<std::path::PathBuf> = if program.as_bytes().contains(&b'/') {
        vec![Path::new(program).to_path_buf()]
    } else {
        let path = std::env::var_os("PATH")
            .unwrap_or_else(|| OsString::from("/usr/local/bin:/bin:/usr/bin"));
        std::env::split_paths(&path)
            .map(|dir| {
                if dir.as_os_str().is_empty() {
                    Path::new(".").join(program)
                } else {
                    dir.join(program)
                }
            })
            .collect()
    };
    let mut denied = false;
    let mut last = Errno::ENOENT;
    for candidate in candidates {
        let Ok(path) = CString::new(candidate.as_os_str().as_bytes()) else {
            continue;
        };
        let Err(e) = nix::unistd::execve(&path, &argv, &env);
        match e {
            Errno::ENOENT | Errno::ENOTDIR | Errno::ESTALE | Errno::ENODEV | Errno::ETIMEDOUT => {}
            Errno::EACCES => denied = true,
            other => return other,
        }
        last = e;
    }
    if denied { Errno::EACCES } else { last }
}

// --------------------------------------------------------------------------
// The state a `stop` and the end of the workload share.

#[derive(Default)]
struct Shared {
    /// The workload's first process has ended and everything is swept.
    ended: bool,
    /// A `stop` is being carried out.
    stopping: bool,
}

type Sync = Arc<(Mutex<Shared>, Condvar)>;

fn lock(sync: &Sync) -> std::sync::MutexGuard<'_, Shared> {
    sync.0
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What was done by a `stop`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Stopped {
    term_sent: bool,
    kill_sent: bool,
    ended: bool,
    refused: Vec<Refused>,
}

/// Sends `signal` once to everything of the workload: the group, and, where
/// the launcher is not the first process, the processes that left it. The
/// answer says whether any process was sent it.
fn signal_everything(group: &Group, signal: nix::sys::signal::Signal) -> Sent {
    let mut sent = group.send_checked(signal);
    sent.merge(sweep::signal_others_checked(signal, group.leader()));
    sent
}

/// Carries out one `stop`: `TERM` to the group (and, as the first process,
/// to every other process of the container, as at the deadline), then
/// `KILL` when `grace` has passed and the workload has not ended. A flag of
/// the answer is true only when a process was sent that signal. A workload
/// that has ended already is answered as `{false, false, true}`.
fn carry_out_stop(
    grace: Duration,
    group: &Group,
    reporter: &Reporter,
    sync: &Sync,
    kill_wait: Duration,
) -> Stopped {
    let mut done = Stopped::default();
    if lock(sync).ended {
        done.ended = true;
        return done;
    }
    let sent = signal_everything(group, nix::sys::signal::Signal::SIGTERM);
    reporter.refused(&sent.refused);
    done.term_sent = sent.any;
    done.refused.extend(sent.refused);
    let wait = |limit: Duration| {
        let deadline = Instant::now() + limit;
        let mut state = lock(sync);
        while !state.ended {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            state = sync
                .1
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
        state.ended
    };
    if wait(grace) {
        done.ended = true;
        return done;
    }
    let sent = signal_everything(group, nix::sys::signal::Signal::SIGKILL);
    reporter.refused(&sent.refused);
    done.kill_sent = sent.any;
    done.refused.extend(sent.refused);
    done.ended = wait(kill_wait);
    done
}

/// TERM, then KILL after [`GRACE`], to the group and everything the
/// launcher reaches, each refusal reported: the launcher's own deadline and
/// the watch of the trees.
fn end_workload(group: &Group, reporter: &Reporter) {
    reporter.refused(&signal_everything(group, nix::sys::signal::Signal::SIGTERM).refused);
    std::thread::sleep(GRACE);
    reporter.refused(&signal_everything(group, nix::sys::signal::Signal::SIGKILL).refused);
}

// --------------------------------------------------------------------------

/// The workload's output, read from one pipe and sent to the agent.
fn pump(
    mut pipe: impl Read + Send + 'static,
    stream: wire::Stream,
    reporter: Reporter,
) -> std::sync::mpsc::Receiver<()> {
    let (done, finished) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name(match stream {
            wire::Stream::Output => "out".to_owned(),
            wire::Stream::Errors => "err".to_owned(),
        })
        .spawn(move || {
            let mut buffer = vec![0u8; OUT_CHUNK];
            loop {
                match pipe.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(n) => reporter.out(stream, &buffer[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            let _ = done.send(());
        });
    if spawned.is_err() {
        // The sender was dropped with the closure: the wait ends at once.
        eprintln!("openseat-launcher: cannot start a thread for the workload's output");
    }
    finished
}

/// Connects to the agent's socket, trying again while it is not there or
/// not yet listening, up to `wait`.
fn connect(path: &Path, wait: Duration) -> Result<UnixStream, String> {
    let started = Instant::now();
    loop {
        match UnixStream::connect(path) {
            Ok(socket) => return Ok(socket),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) && started.elapsed() < wait =>
            {
                std::thread::sleep(CONNECT_EVERY);
            }
            Err(e) => {
                return Err(format!(
                    "cannot connect to the agent's socket {}: {e}",
                    path.display()
                ));
            }
        }
    }
}

/// Reaps every child until the workload's first process has ended; see
/// `exec::wait_for`.
fn wait_for(leader: Pid, group: &Group) -> Option<rustix::process::WaitStatus> {
    let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT;
    loop {
        let pid = match nix::sys::wait::waitid(Id::All, flags) {
            Ok(
                WaitStatus::Exited(pid, _)
                | WaitStatus::Signaled(pid, _, _)
                | WaitStatus::Stopped(pid, _)
                | WaitStatus::PtraceEvent(pid, _, _)
                | WaitStatus::PtraceSyscall(pid)
                | WaitStatus::Continued(pid),
            ) => pid.as_raw(),
            Ok(WaitStatus::StillAlive) | Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => return None,
        };
        let Some(pid) = Pid::from_raw(pid) else {
            continue;
        };
        if pid == leader {
            group.clear();
            let _ = rustix::process::kill_process_group(leader, Signal::KILL);
            sweep::signal_all(nix::sys::signal::Signal::SIGKILL);
        }
        match rustix::process::waitpid(Some(pid), WaitOptions::empty()) {
            Ok(Some((_, status))) if pid == leader => return Some(status),
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(_) if pid == leader => return None,
            Err(_) => {}
        }
    }
}

/// Overwrites the bytes of the values, so that they do not stay in the
/// memory this process gives back (L4). The compiler is kept from dropping
/// the writes.
fn wipe(vars: Vec<(OsString, OsString)>) {
    for (name, value) in vars {
        wipe_bytes(name.into_vec());
        wipe_bytes(value.into_vec());
    }
}

fn wipe_bytes(mut bytes: Vec<u8>) {
    bytes.fill(0);
    std::hint::black_box(&bytes);
}

/// Waits for `env`, answering a `stop` that comes first. `Ok(None)` is a
/// stop: the workload is not started.
fn await_environment(
    socket: &mut UnixStream,
    reporter: &Reporter,
) -> Result<Option<Vec<(OsString, OsString)>>, String> {
    loop {
        match wire::read_frame(socket) {
            Ok(Some(wire::Frame::Env { entries })) => {
                let mut vars = Vec::with_capacity(entries.len());
                for wire::EnvEntry { name, value } in entries {
                    // A name `Command` cannot take is dropped, and said.
                    if name.is_empty()
                        || name.contains('=')
                        || name.contains('\0')
                        || value.contains(&0)
                    {
                        reporter.say("a variable of the environment has a name or a value that cannot be used, and is left out");
                        wipe_bytes(value);
                        continue;
                    }
                    vars.push((OsString::from(name), OsString::from_vec(value)));
                }
                return Ok(Some(vars));
            }
            Ok(Some(wire::Frame::Stop { .. })) => {
                reporter.send_priority(&wire::Frame::StopResult(wire::StopResult {
                    ended: true,
                    ..wire::StopResult::default()
                }));
                return Ok(None);
            }
            Ok(Some(_)) => {}
            Ok(None) => return Err("the agent closed the socket before the environment".to_owned()),
            Err(e) => {
                return Err(format!(
                    "the agent's socket failed before the environment: {e}"
                ));
            }
        }
    }
}

/// Runs the launcher: see the module.
pub fn run(options: &Options) -> u8 {
    let Some(socket_path) = &options.agent_socket else {
        eprintln!("openseat-launcher: no agent socket was given");
        return 2;
    };
    let Some((program, rest)) = options.command.split_first() else {
        return 2;
    };
    // Not dumpable before any child exists: the workload is of the same
    // user and must not read this process's memory.
    if let Err(e) =
        rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
    {
        eprintln!("openseat-launcher: cannot make itself not dumpable: {e}");
        return 126;
    }
    let init = sweep::is_init();
    sweep::become_reaper();
    let mut socket = match connect(socket_path, options.agent_wait) {
        Ok(socket) => socket,
        Err(why) => {
            eprintln!("openseat-launcher: {why}");
            return 126;
        }
    };
    let reporter = match socket.try_clone() {
        Ok(writer) => Reporter::new(writer),
        Err(e) => {
            eprintln!("openseat-launcher: cannot use the agent's socket: {e}");
            return 126;
        }
    };
    // Whatever way the launcher ends, what was queued is written first.
    let _drain = DrainOnDrop(reporter.clone());
    let hello = wire::Frame::Hello {
        version: wire::VERSION,
        pid: u32::try_from(rustix::process::getpid().as_raw_nonzero().get()).unwrap_or(0),
    };
    if !reporter.send(&hello) {
        eprintln!("openseat-launcher: the agent's socket cannot be written");
        return 126;
    }
    let vars = match await_environment(&mut socket, &reporter) {
        Ok(Some(vars)) => vars,
        Ok(None) => {
            reporter.send(&wire::Frame::Ended(wire::Ended {
                code: Some(i32::from(STOPPED_BEFORE_START)),
                signal: None,
                deadline: false,
            }));
            return STOPPED_BEFORE_START;
        }
        Err(why) => {
            eprintln!("openseat-launcher: {why}");
            return 126;
        }
    };
    rustix::process::umask(rustix::fs::Mode::from_bits_truncate(
        crate::exec::WORKLOAD_MASK,
    ));

    // The report channel of the start: its far end is the workload's
    // standard input until it is replaced by /dev/null (`start_reporting`).
    let (status_here, status_there) = match UnixStream::pair() {
        Ok(pair) => pair,
        Err(e) => {
            reporter.say(&format!("cannot make the report channel of the start: {e}"));
            return end_before_start(&reporter, 126);
        }
    };
    let mut command = signals::unblocked_by(START_MODE, program);
    command.args(rest).env_clear();
    for kept in ["PATH", "LANG"] {
        if let Some(value) = std::env::var_os(kept) {
            command.env(kept, value);
        }
    }
    for (name, value) in &vars {
        command.env(name, value);
    }
    command
        .stdin(Stdio::from(OwnedFd::from(status_there)))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let spawned = command.spawn();
    // The launcher's own copies of the values are cleared; what `Command`
    // held is dropped (and not cleared: the standard library gives no way)
    // with `command` just below; the frame's own buffer belongs to the wire
    // module and is not reached from here.
    wipe(vars);
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => {
            reporter.say(&format!("cannot run `{}`: {e}", program.to_string_lossy()));
            return end_before_start(&reporter, 126);
        }
    };
    // The command's copy of the channel's far end, and the environment it
    // held, are dropped now: the channel reaches its end when the program
    // is executed, not when this process ends.
    drop(command);
    let Some(leader) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) else {
        reporter.say("the command has no process id");
        sweep::end_all();
        return end_before_start(&reporter, 126);
    };
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        reporter.say("cannot read the command's output");
        sweep::end_all();
        return end_before_start(&reporter, 126);
    };

    // What the start answered: the line `start` and then the end of the
    // channel (the program was executed), or `fail <ERRNO>`.
    let mut answer = String::new();
    let read = {
        let here = status_here;
        let _ = here.set_read_timeout(Some(START_WAIT));
        here.take(256).read_to_string(&mut answer)
    };
    let group = Arc::new(Group::default());
    group.set(leader.as_raw_nonzero().get());
    let failure: Option<String> = match (read, answer.trim()) {
        (Err(_), _) => Some("ESTARTTIMEOUT".to_owned()),
        (Ok(_), "start") => None,
        (Ok(_), told) => Some(
            told.lines()
                .find_map(|line| line.strip_prefix("fail "))
                .map_or_else(|| "ESTART".to_owned(), str::to_owned),
        ),
    };
    if let Some(answer) = failure {
        // Not executed: the helper ends at once with 126 or 127 (or it
        // never answered and is ended here). It is the workload's first
        // process and is reaped here.
        if answer == "ESTARTTIMEOUT" {
            group.send(nix::sys::signal::Signal::SIGKILL);
        }
        let status = wait_for(leader, &group);
        sweep::end_all();
        let code = status
            .and_then(|s| s.exit_status())
            .map_or(126, |c| u8::try_from(c).unwrap_or(126));
        reporter.say(&format!(
            "cannot run `{}`: {answer}",
            program.to_string_lossy()
        ));
        reporter.send(&wire::Frame::ExecFailed {
            errno: answer,
            command: program.to_string_lossy().into_owned(),
        });
        reporter.send(&wire::Frame::Ended(wire::Ended {
            code: Some(i32::from(code)),
            signal: None,
            deadline: false,
        }));
        return code;
    }
    reporter.send(&wire::Frame::Started {
        pid: u32::try_from(leader.as_raw_nonzero().get()).unwrap_or(0),
    });

    let out_done = pump(stdout, wire::Stream::Output, reporter.clone());
    let err_done = pump(stderr, wire::Stream::Errors, reporter.clone());

    // Signals that came before the command started are pending and are
    // passed on now, each refusal reported.
    {
        let passing = reporter.clone();
        if signals::pass_on_reporting(Arc::clone(&group), move |refused| passing.refused(&refused))
            .is_err()
        {
            reporter.say("cannot pass signals on: the command is ended");
            sweep::signal_all(nix::sys::signal::Signal::SIGKILL);
        }
    }
    let sync: Sync = Arc::default();

    // The agent's `stop` messages, one after another.
    {
        let (group, reporter, sync) = (Arc::clone(&group), reporter.clone(), Arc::clone(&sync));
        let failed = reporter.clone();
        let started = std::thread::Builder::new()
            .name("agent".to_owned())
            .spawn(move || {
                loop {
                    match wire::read_frame(&mut socket) {
                        Ok(Some(wire::Frame::Stop { grace_ms })) => {
                            lock(&sync).stopping = true;
                            let asked = Duration::from_millis(grace_ms);
                            let grace = asked.min(MAX_STOP_GRACE);
                            if grace < asked {
                                reporter.say(&format!(
                                    "the grace of the stop, {grace_ms} ms, is capped to {} ms",
                                    grace.as_millis()
                                ));
                            }
                            let done = carry_out_stop(grace, &group, &reporter, &sync, KILL_WAIT);
                            reporter.send_priority(&wire::Frame::StopResult(wire::StopResult {
                                term_sent: done.term_sent,
                                kill_sent: done.kill_sent,
                                ended: done.ended,
                                refused: done
                                    .refused
                                    .iter()
                                    .map(|r| wire::Refused {
                                        signal: signal_name(r.signal),
                                        errno: errno_name(r.errno as i32),
                                    })
                                    .collect(),
                            }));
                            lock(&sync).stopping = false;
                            sync.1.notify_all();
                        }
                        // Nothing else is meant for the launcher once the
                        // workload runs.
                        Ok(Some(_)) => {}
                        // The socket closed: the launcher does not stop the
                        // workload by itself (C53). It goes on and drops
                        // what it cannot send.
                        Ok(None) | Err(_) => return,
                    }
                }
            });
        if started.is_err() {
            failed.say("cannot listen to the agent: the command is ended");
            sweep::signal_all(nix::sys::signal::Signal::SIGKILL);
        }
    }

    let deadline_hit = Arc::new(AtomicBool::new(false));
    if let Some(deadline) = options.deadline {
        let (hit, to, rep) = (
            Arc::clone(&deadline_hit),
            Arc::clone(&group),
            reporter.clone(),
        );
        let started = std::thread::Builder::new()
            .name("deadline".to_owned())
            .spawn(move || {
                std::thread::sleep(deadline);
                hit.store(true, Ordering::SeqCst);
                end_workload(&to, &rep);
            });
        if started.is_err() {
            reporter.say("cannot keep the deadline: the command is ended");
            sweep::signal_all(nix::sys::signal::Signal::SIGKILL);
        }
    }
    let tree_hit = Arc::new(AtomicBool::new(false));
    let tree_why: Arc<Mutex<Option<String>>> = Arc::default();
    if !options.watch.is_empty() {
        let (hit, deadline) = (Arc::clone(&tree_hit), Arc::clone(&deadline_hit));
        let (to, rep) = (Arc::clone(&group), reporter.clone());
        let (watched, every) = (options.watch.clone(), options.watch_every);
        let said = Arc::clone(&tree_why);
        let started = std::thread::Builder::new()
            .name("watch".to_owned())
            .spawn(move || {
                loop {
                    std::thread::sleep(every);
                    if deadline.load(Ordering::SeqCst) {
                        return;
                    }
                    let Some(why) = watched.iter().find_map(|w| match watch::measure(w) {
                        Measured::Over(why) => Some(why),
                        Measured::Within { .. } => None,
                    }) else {
                        continue;
                    };
                    if deadline.load(Ordering::SeqCst) {
                        return;
                    }
                    rep.say(&format!(
                        "a tree of the run is past its limit, {why}: the command is ended"
                    ));
                    if let Ok(mut said) = said.lock() {
                        *said = Some(why);
                    }
                    hit.store(true, Ordering::SeqCst);
                    end_workload(&to, &rep);
                    return;
                }
            });
        if started.is_err() {
            reporter.say("cannot watch the run's trees: the command is ended");
            sweep::signal_all(nix::sys::signal::Signal::SIGKILL);
        }
    }

    let ended = wait_for(leader, &group);
    // Nothing of the workload is left: as the first process, no other
    // process of the container.
    sweep::end_all();
    {
        let mut state = lock(&sync);
        state.ended = true;
        sync.1.notify_all();
        // A `stop` in progress answers before the end is told.
        let until = Instant::now() + KILL_WAIT + Duration::from_secs(1);
        while state.stopping && Instant::now() < until {
            state = sync
                .1
                .wait_timeout(state, Duration::from_millis(100))
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
    }
    // The output is read to its end: every process that held a pipe is gone.
    let _ = out_done.recv_timeout(OUTPUT_END);
    let _ = err_done.recv_timeout(OUTPUT_END);
    let _ = child.wait();

    let mut status_code = None;
    let mut signal = None;
    let status = match ended {
        Some(status) => {
            status_code = status.exit_status();
            signal = status.terminating_signal();
            match (status_code, signal) {
                (Some(code), _) => u8::try_from(code).unwrap_or(1),
                (None, Some(signal)) => u8::try_from(128 + signal).unwrap_or(255),
                (None, None) => 1,
            }
        }
        None => {
            reporter.say("the command's end was not seen");
            1
        }
    };
    let deadline = deadline_hit.load(Ordering::SeqCst);
    if deadline {
        reporter.say("the command was ended at its deadline");
    }
    let tree_limit = tree_hit.load(Ordering::SeqCst) && !deadline;
    let status = if tree_limit {
        let why = tree_why
            .lock()
            .ok()
            .and_then(|why| why.clone())
            .unwrap_or_else(|| "its measure was not kept".to_owned());
        reporter.say(&format!(
            "a tree of the run is past its limit, {why}: the command was ended"
        ));
        TREE_LIMIT_STATUS
    } else {
        status
    };
    if !init && !sweep::descendants().is_empty() {
        reporter.say("a process of the command could not be ended");
    }
    let lost = reporter.inner.lost.load(Ordering::Relaxed);
    if lost > 0 {
        eprintln!(
            "openseat-launcher: {lost} bytes of output were dropped: the agent could not take them"
        );
    }
    // The frame has no field for a tree past its limit: the code says it,
    // as the status of `exec` does (`TREE_LIMIT_STATUS`).
    reporter.send(&wire::Frame::Ended(wire::Ended {
        code: if tree_limit {
            Some(i32::from(TREE_LIMIT_STATUS))
        } else {
            status_code
        },
        signal: if tree_limit { None } else { signal },
        deadline,
    }));
    status
}

/// Waits at the end of the launcher for the frames queued to be written.
struct DrainOnDrop(Reporter);

impl Drop for DrainOnDrop {
    fn drop(&mut self) {
        self.0.drain(DRAIN);
    }
}

/// Ends the launcher before the workload ran, telling the agent.
fn end_before_start(reporter: &Reporter, status: u8) -> u8 {
    reporter.send(&wire::Frame::Ended(wire::Ended {
        code: Some(i32::from(status)),
        signal: None,
        deadline: false,
    }));
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_are_named_and_the_others_are_numbered() {
        assert_eq!(
            errno_name(rustix::io::Errno::NOEXEC.raw_os_error()),
            "ENOEXEC"
        );
        assert_eq!(
            errno_name(rustix::io::Errno::NOENT.raw_os_error()),
            "ENOENT"
        );
        assert_eq!(
            errno_name(rustix::io::Errno::ACCESS.raw_os_error()),
            "EACCES"
        );
        assert_eq!(errno_name(rustix::io::Errno::PERM.raw_os_error()), "EPERM");
        assert_eq!(errno_name(9999), "E9999");
    }

    fn quiet_reporter() -> Reporter {
        let (here, _there) = UnixStream::pair().unwrap();
        Reporter::new(here)
    }

    #[test]
    fn a_stop_after_the_end_answers_nothing_sent_and_ended() {
        let sync: Sync = Arc::default();
        lock(&sync).ended = true;
        let group = Group::default();
        group.set(1);
        let done = carry_out_stop(
            Duration::from_secs(5),
            &group,
            &quiet_reporter(),
            &sync,
            Duration::from_millis(10),
        );
        assert_eq!(
            done,
            Stopped {
                term_sent: false,
                kill_sent: false,
                ended: true,
                refused: Vec::new()
            }
        );
    }

    #[test]
    fn a_stop_with_nothing_to_signal_does_not_claim_a_signal_sent() {
        let sync: Sync = Arc::default();
        let group = Group::default();
        let done = carry_out_stop(
            Duration::from_millis(10),
            &group,
            &quiet_reporter(),
            &sync,
            Duration::from_millis(10),
        );
        assert!(!done.term_sent && !done.kill_sent && !done.ended);
    }

    #[test]
    fn control_frames_pass_a_reader_that_does_not_read_output() {
        let (here, there) = UnixStream::pair().unwrap();
        let reporter = Reporter::new(here);
        // Far more than the socket and the queue hold, from a thread: the
        // output is dropped after the timeout, and not the control frame.
        let out = reporter.clone();
        let filler = std::thread::spawn(move || {
            let chunk = vec![b'x'; OUT_CHUNK];
            for _ in 0..200 {
                out.out(wire::Stream::Output, &chunk);
            }
        });
        std::thread::sleep(Duration::from_millis(300));
        reporter.send_priority(&wire::Frame::StopResult(wire::StopResult {
            ended: true,
            ..wire::StopResult::default()
        }));
        let mut there = there;
        let mut got_result = false;
        there
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        while let Ok(Some(frame)) = wire::read_frame(&mut there) {
            if matches!(frame, wire::Frame::StopResult(_)) {
                got_result = true;
                break;
            }
        }
        assert!(got_result);
        drop(there);
        let _ = filler.join();
    }
}
