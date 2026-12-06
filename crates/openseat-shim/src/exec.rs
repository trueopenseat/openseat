//! `shim exec` and `shim relay`: the shim as the first process of a
//! container (C82, C94, C95).
//!
//! ```text
//! shim exec --env <dir>/env --log <file> [--deadline <secs>] [--exit <dir>/exit] -- <command...>
//! shim relay --socket <proxy socket> --port <port> --log <file> [--env <dir>/env]
//!            [--deadline <secs>] [--exit <dir>/exit] -- <build command...>
//! ```
//!
//! In this order, before the workload starts:
//!
//! 0.  The exit record's place is reserved (C115, see `exit`): a new file
//!     of a random name with the record's full size written, held open.
//!     If that fails there will be no record, and whatever lies at its
//!     name is removed at the end.
//! 1.  The log file, which the Hub made and mounted (C69, C96), is opened
//!     with `O_WRONLY | O_APPEND | O_NOFOLLOW` and must be a regular file;
//!     or, where `--log` names a Unix socket (a build's or a run's,
//!     C138(1)), the socket is connected to and the Hub writes the log.
//!     It becomes the workload's standard output and error, and the
//!     shim's own messages go there too. A socket is not given to the
//!     workload itself: the workload writes into a pipe, and a thread of
//!     the shim copies what comes to the socket ([`forward`]). When the
//!     Hub goes away (it stopped, and a new Hub takes the run up, C136(2)),
//!     the workload writes on: what comes while nothing listens is lost
//!     and counted, the socket's path is connected to again about once a
//!     second, and the first line through a new connection says how many
//!     bytes were lost.
//! 2.  `oom_kill` of the container's cgroup is read from `memory.events`
//!     (OOM1).
//! 3.  The environment file is read and removed (S8-7). Its variables go
//!     to the workload's environment only, beside `PATH` and `LANG` as the
//!     container was given them (C93) when the file does not set them;
//!     nothing else of the shim's environment is passed on.
//! 4.  The mask becomes 0007 (C95).
//! 5.  For `relay`: the relay listens on `127.0.0.1:<port>` (C8).
//! 6.  The command starts in a process group of its own, with standard
//!     input from `/dev/null`.
//!
//! Before all of these, as the first thing the program does, it closes
//! every descriptor above 2 it inherited and blocks the signals it passes
//! on (see `signals`). The command gets standard input, output and error
//! and nothing else, and starts with no signal blocked.
//!
//! Then the shim waits, reaping every child that ends: as the first
//! process of a container every orphan of it is its child; run anywhere
//! else, it makes itself the reaper of its descendants. `TERM`, `INT`,
//! `HUP`, `QUIT`, `USR1` and `USR2` sent to the shim are passed on to the
//! workload's process group, each as it comes. At the deadline it sends
//! `TERM` to the group and, [`GRACE`] later, `KILL`. When the workload's
//! first process has ended, the rest of its group is killed and, as the
//! first process, every other process of the container; all of them are
//! reaped. Then `oom_kill` is read again, the
//! exit record is written into its place (C94, C115), and the shim exits with the workload's
//! status: its exit status, or 128 plus the signal that ended it. A
//! command that cannot be run ends the shim with 127 (not found) or 126.
//!
use crate::signals::{self, Group};
use crate::sweep;
use nix::sys::wait::{Id, WaitPidFlag, WaitStatus};
use openseat_shim::exit::{self, ExitRecord, Failure};
use openseat_shim::{envfile, relay};
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use rustix::process::{Pid, Signal, WaitOptions};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How long the workload has between `TERM` and `KILL` at its deadline.
pub const GRACE: Duration = Duration::from_secs(5);

/// The mask the workload starts with (C95).
pub const WORKLOAD_MASK: u32 = 0o007;

/// The longest deadline: ten years.
const MAX_DEADLINE: u64 = 10 * 365 * 24 * 3600;

/// What `exec` or `relay` was asked to do.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub env: Option<PathBuf>,
    pub log: PathBuf,
    pub deadline: Option<Duration>,
    pub exit: Option<PathBuf>,
    /// For `relay`: the proxy's socket and the port to listen on.
    pub relay: Option<(PathBuf, u16)>,
    pub command: Vec<OsString>,
}

/// Reads the options of `exec` (`relay == false`) or `relay`.
pub fn options(args: &[OsString], relaying: bool) -> Result<Options, String> {
    let mode = if relaying { "relay" } else { "exec" };
    let usage = if relaying {
        "`relay` takes --socket <path> --port <port> --log <file> [--env <file>] \
         [--deadline <secs>] [--exit <file>] -- <command>"
    } else {
        "`exec` takes --env <file> --log <file> [--deadline <secs>] [--exit <file>] -- <command>"
    };
    let Some(dashes) = args.iter().position(|a| a == "--") else {
        return Err(usage.to_owned());
    };
    let (flags, command) = (
        args.get(..dashes).unwrap_or(&[]),
        args.get(dashes + 1..).unwrap_or(&[]),
    );
    if command.is_empty() {
        return Err(usage.to_owned());
    }
    let mut found: Vec<(&str, &OsString)> = Vec::new();
    let mut it = flags.iter();
    while let Some(flag) = it.next() {
        let name = match flag.to_str() {
            Some(name @ ("--env" | "--log" | "--deadline" | "--exit")) => name,
            Some(name @ ("--socket" | "--port")) if relaying => name,
            _ => {
                return Err(format!(
                    "`{mode}` does not take `{}`; {usage}",
                    flag.to_string_lossy()
                ));
            }
        };
        let Some(value) = it.next() else {
            return Err(format!("`{name}` needs a value; {usage}"));
        };
        if found.iter().any(|(seen, _)| *seen == name) {
            return Err(format!("`{name}` is given twice"));
        }
        found.push((name, value));
    }
    let get = |name: &str| {
        found
            .iter()
            .find(|(seen, _)| *seen == name)
            .map(|(_, v)| *v)
    };
    let path = |name: &str| -> Result<Option<PathBuf>, String> {
        match get(name) {
            None => Ok(None),
            Some(v) if Path::new(v).is_absolute() => Ok(Some(PathBuf::from(v))),
            Some(_) => Err(format!("`{name}` is not an absolute path")),
        }
    };
    let env = path("--env")?;
    if env.is_none() && !relaying {
        return Err(format!("`--env` is missing; {usage}"));
    }
    let Some(log) = path("--log")? else {
        return Err(format!("`--log` is missing; {usage}"));
    };
    let deadline = match get("--deadline") {
        None => None,
        Some(v) => Some(
            v.to_str()
                .and_then(|t| t.parse::<u64>().ok())
                .filter(|s| (1..=MAX_DEADLINE).contains(s))
                .map(Duration::from_secs)
                .ok_or("`--deadline` is not a number of seconds from 1 to ten years")?,
        ),
    };
    let relay = if relaying {
        let Some(socket) = path("--socket")? else {
            return Err(format!("`--socket` is missing; {usage}"));
        };
        let port = get("--port")
            .and_then(|v| v.to_str())
            .and_then(|t| t.parse::<u16>().ok())
            .filter(|p| *p >= 1024)
            .ok_or("`--port` is not an unprivileged port")?;
        Some((socket, port))
    } else {
        None
    };
    Ok(Options {
        env,
        log,
        deadline,
        exit: path("--exit")?,
        relay,
        command: command.to_vec(),
    })
}

/// The directory and the name of a path given to the shim.
fn split(path: &Path) -> Option<(&Path, &OsStr)> {
    Some((path.parent()?, path.file_name()?))
}

fn open_dir(path: &Path) -> rustix::io::Result<OwnedFd> {
    rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

/// The shim's messages: into the log when it is open, and to standard
/// error.
struct Say {
    log: Option<File>,
    /// The copy of a log socket's pipe, while it runs.
    forward: Option<Forwarding>,
}

impl Say {
    fn line(&mut self, message: &str) {
        eprintln!("openseat-shim: {message}");
        if let Some(log) = &mut self.log {
            let _ = writeln!(log, "openseat-shim: {message}");
        }
    }

    /// Closes the shim's end of the log and, for a log socket, waits up
    /// to [`FORWARD_END`] for what is in the pipe to reach the socket.
    fn close(&mut self) {
        self.log = None;
        if let Some(forwarding) = self.forward.take() {
            let _ = forwarding.done.recv_timeout(FORWARD_END);
        }
    }
}

/// How long the shim waits at its end for the log's copy to finish.
pub const FORWARD_END: Duration = Duration::from_secs(10);

/// How often a log socket that went away is connected to again, at most.
pub const RECONNECT: Duration = Duration::from_secs(1);

/// How long one write to a log socket may wait (C139, DH5): a Hub that is
/// stopped or frozen and reads nothing holds the workload's writes no
/// longer than this; the connection is then dropped and what comes is
/// counted as lost, as for a socket that went away.
pub const LOG_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the copy waits for a connection made aside before it goes on
/// without it (C139, DH5).
pub const CONNECT_WAIT: Duration = Duration::from_millis(200);

/// The thread that copies a log socket's pipe ([`forward`]); `done` says
/// it has ended.
struct Forwarding {
    done: std::sync::mpsc::Receiver<()>,
}

/// Connects to the log socket at `path` in a thread of its own, so that a
/// listener that accepts nothing never holds the copy: the answer comes
/// through the receiver, its writes bounded by [`LOG_WRITE_TIMEOUT`].
fn connect_aside(path: &Path) -> std::sync::mpsc::Receiver<std::os::unix::net::UnixStream> {
    let (tell, answer) = std::sync::mpsc::channel();
    let path = path.to_path_buf();
    let _ = std::thread::Builder::new()
        .name("log-connect".to_owned())
        .spawn(move || {
            if let Ok(stream) = std::os::unix::net::UnixStream::connect(&path) {
                let _ = stream.shutdown(std::net::Shutdown::Read);
                let _ = stream.set_write_timeout(Some(LOG_WRITE_TIMEOUT));
                let _ = tell.send(stream);
            }
        });
    answer
}

/// Copies what the workload writes into the pipe `from` to the log socket
/// at `path`, through `conn` while it lasts. A write that fails, or waits
/// longer than [`LOG_WRITE_TIMEOUT`], drops the connection; what comes
/// then is counted as lost, and `path` is connected to again, aside and
/// one attempt at a time, at most once per [`RECONNECT`], when something
/// is to be written and at the end. A new connection's first line says
/// how many bytes were lost. Ends when every writer of the pipe has
/// closed it.
fn forward(from: std::io::PipeReader, conn: std::os::unix::net::UnixStream, path: PathBuf) {
    use std::io::Read;
    use std::sync::mpsc::TryRecvError;
    let _ = conn.set_write_timeout(Some(LOG_WRITE_TIMEOUT));
    let mut from = from;
    let mut conn = Some(conn);
    let mut lost: u64 = 0;
    let mut tried = std::time::Instant::now();
    let mut pending: Option<std::sync::mpsc::Receiver<std::os::unix::net::UnixStream>> = None;
    let mut buf = vec![0u8; 64 * 1024];
    // A connection made aside, given the count of what was lost.
    let take = |stream: std::os::unix::net::UnixStream, lost: &mut u64| {
        let mut stream = stream;
        let line = format!(
            "openseat-shim: {lost} bytes of the log were lost while nothing listened or read\n",
            lost = *lost
        );
        stream.write_all(line.as_bytes()).ok()?;
        *lost = 0;
        Some(stream)
    };
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if conn.is_none() {
            match pending.as_ref().map(std::sync::mpsc::Receiver::try_recv) {
                Some(Ok(stream)) => {
                    pending = None;
                    conn = take(stream, &mut lost);
                }
                Some(Err(TryRecvError::Disconnected)) => pending = None,
                Some(Err(TryRecvError::Empty)) => {}
                None if tried.elapsed() >= RECONNECT => {
                    tried = std::time::Instant::now();
                    let answer = connect_aside(&path);
                    match answer.recv_timeout(CONNECT_WAIT) {
                        Ok(stream) => conn = take(stream, &mut lost),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => pending = Some(answer),
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
                    }
                }
                None => {}
            }
        }
        let written = conn
            .as_mut()
            .is_some_and(|c| c.write_all(&buf[..n]).is_ok());
        if !written {
            if conn.take().is_some() {
                tried = std::time::Instant::now();
            }
            lost = lost.saturating_add(n as u64);
        }
    }
    if conn.is_none() && lost > 0 {
        let answer = pending.unwrap_or_else(|| connect_aside(&path));
        if let Ok(stream) = answer.recv_timeout(LOG_WRITE_TIMEOUT) {
            let _ = take(stream, &mut lost);
        }
    }
}

/// Opens the log file the Hub made: for appending, without following a
/// link, and only a regular file. It is never created here. A Unix
/// socket at that path (a build's, C138(1)) is connected to instead: the
/// Hub listens on it and keeps the log itself, so that no file of the
/// Hub's is writable in the container.
fn open_log(path: &Path) -> Result<(File, Option<Forwarding>), String> {
    if let Ok(meta) = rustix::fs::lstat(path)
        && rustix::fs::FileType::from_raw_mode(meta.st_mode) == rustix::fs::FileType::Socket
    {
        let stream = std::os::unix::net::UnixStream::connect(path)
            .map_err(|e| format!("cannot connect to the log socket {}: {e}", path.display()))?;
        let _ = stream.shutdown(std::net::Shutdown::Read);
        let (reader, writer) =
            std::io::pipe().map_err(|e| format!("cannot make the log's pipe: {e}"))?;
        let (tell, done) = std::sync::mpsc::channel();
        let path = path.to_path_buf();
        std::thread::Builder::new()
            .name("log".to_owned())
            .spawn(move || {
                forward(reader, stream, path);
                let _ = tell.send(());
            })
            .map_err(|e| format!("cannot copy the log to its socket: {e}"))?;
        return Ok((File::from(OwnedFd::from(writer)), Some(Forwarding { done })));
    }
    let flags = OFlags::WRONLY
        | OFlags::APPEND
        | OFlags::NOFOLLOW
        | OFlags::NOCTTY
        | OFlags::NONBLOCK
        | OFlags::CLOEXEC;
    let fd = rustix::fs::open(path, flags, Mode::empty())
        .map_err(|e| format!("cannot open the log file {}: {e}", path.display()))?;
    let stat = rustix::fs::fstat(&fd).map_err(|e| format!("cannot look at the log file: {e}"))?;
    if rustix::fs::FileType::from_raw_mode(stat.st_mode) != rustix::fs::FileType::RegularFile {
        return Err(format!(
            "the log file {} is not a regular file",
            path.display()
        ));
    }
    Ok((File::from(fd), None))
}

/// `oom_kill` of this process's cgroup, from `memory.events`; `None`
/// where it cannot be read (no cgroup v2, no memory controller).
pub fn oom_kills() -> Option<u64> {
    let cgroups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    // cgroup v2: the one line `0::<path>`.
    let path = cgroups.lines().find_map(|line| line.strip_prefix("0::"))?;
    if !path.starts_with('/') || path.split('/').any(|part| part == "..") {
        return None;
    }
    let file = format!("/sys/fs/cgroup{}/memory.events", path.trim_end_matches('/'));
    let events = std::fs::read_to_string(file).ok()?;
    events
        .lines()
        .find_map(|line| line.strip_prefix("oom_kill "))
        .and_then(|n| n.trim().parse().ok())
}

/// Reaps every child until the workload's first process has ended, and
/// returns how it ended. When it has ended, and before it is reaped (its
/// id, and so its group's, is not given to another process while it is a
/// zombie), no signal is passed on any more and every other process the
/// shim can reach is killed (`sweep`).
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
            Ok(_) | Err(Errno::INTR) => {}
            Err(_) if pid == leader => return None,
            Err(_) => {}
        }
    }
}

/// Runs `exec`.
pub fn exec(args: &[OsString]) -> u8 {
    match options(args, false) {
        Ok(options) => run(&options),
        Err(why) => {
            eprintln!("openseat-shim: {why}");
            2
        }
    }
}

/// Runs `relay`: the relay beside the command, which ends as the helper's
/// relay ends (`openseat_shim::relay::ended_with`).
pub fn relay(args: &[OsString]) -> u8 {
    match options(args, true) {
        Ok(options) => relay::ended_with(run(&options), None),
        Err(why) => {
            eprintln!("openseat-shim: {why}");
            2
        }
    }
}

/// The steps before the command starts. On failure the message, already
/// said, and what failed. The environment file is read and removed
/// first, so that it is gone on every path out of the mode, the log
/// file's failure too.
fn prepare(options: &Options, say: &mut Say) -> Result<(File, Vec<(OsString, OsString)>), Failure> {
    let vars = match &options.env {
        None => Ok(Vec::new()),
        Some(env) => split(env)
            .ok_or_else(|| "the environment file's path has no name".to_owned())
            .and_then(|(dir, name)| {
                let dir =
                    open_dir(dir).map_err(|e| format!("cannot open {}: {e}", dir.display()))?;
                let name = name
                    .to_str()
                    .ok_or("the environment file's name is not text")?;
                envfile::read_and_remove(dir.as_fd(), name).map_err(|e| e.to_string())
            }),
    };
    let log = match open_log(&options.log) {
        Ok((log, forward)) => {
            say.forward = forward;
            log
        }
        Err(why) => {
            say.line(&why);
            return Err(Failure::Log);
        }
    };
    say.log = log.try_clone().ok();
    match vars {
        Ok(vars) => Ok((log, vars)),
        Err(why) => {
            say.line(&format!("the environment file cannot be used: {why}"));
            Err(Failure::Env)
        }
    }
}

/// The exit record's place, taken before the command starts (C115).
enum Place {
    /// No `--exit`.
    None,
    Reserved(exit::Reservation),
    /// It could not be reserved: there will be no record, and whatever
    /// lies at its name is removed at the end.
    Unreserved {
        at: Option<(OwnedFd, String)>,
        why: String,
    },
}

fn reserve(options: &Options) -> Place {
    let Some(path) = &options.exit else {
        return Place::None;
    };
    let unreserved = |at, why: String| Place::Unreserved { at, why };
    let Some((dir, name)) = split(path) else {
        return unreserved(None, "the exit record's path has no name".to_owned());
    };
    let dir = match open_dir(dir) {
        Ok(dir) => dir,
        Err(e) => return unreserved(None, format!("cannot open {}: {e}", dir.display())),
    };
    let Some(name) = name.to_str() else {
        return unreserved(None, "the exit record's name is not text".to_owned());
    };
    let held = match dir.try_clone() {
        Ok(held) => held,
        Err(e) => return unreserved(Some((dir, name.to_owned())), e.to_string()),
    };
    match exit::reserve(held, name) {
        Ok(reservation) => Place::Reserved(reservation),
        Err(e) => unreserved(Some((dir, name.to_owned())), e.to_string()),
    }
}

/// Writes the record into its place; where that fails, or it had none,
/// there is no record.
fn write_record(place: Place, record: &ExitRecord, say: &mut Say) {
    match place {
        Place::None => {}
        Place::Reserved(reservation) => {
            if let Err(e) = reservation.commit(record) {
                say.line(&format!(
                    "the exit record cannot be written, so there is none: {e}"
                ));
            }
        }
        Place::Unreserved { at, why } => {
            if let Some((dir, name)) = at {
                let _ = exit::clear(dir.as_fd(), &name);
            }
            say.line(&format!(
                "the exit record could not be reserved, so there is none: {why}"
            ));
        }
    }
}

/// Ends the mode before the command ran: the record says what failed.
fn failed(place: Place, say: &mut Say, failure: Failure, status: u8) -> u8 {
    let record = ExitRecord {
        status: Some(i32::from(status)),
        failed: Some(failure),
        ..ExitRecord::default()
    };
    write_record(place, &record, say);
    say.close();
    status
}

/// Runs the workload as given and returns the status to end with.
pub fn run(options: &Options) -> u8 {
    let mut say = Say {
        log: None,
        forward: None,
    };
    let init = sweep::is_init();
    // Orphans of the workload become this process's children, so that it
    // reaps them as the first process of a container would.
    sweep::become_reaper();
    // The record's place is taken before anything of the command's runs.
    let place = reserve(options);
    let oom_before = oom_kills();
    let (log, vars) = match prepare(options, &mut say) {
        Ok(prepared) => prepared,
        Err(failure) => return failed(place, &mut say, failure, 126),
    };
    rustix::process::umask(Mode::from_bits_truncate(WORKLOAD_MASK));
    if let Some((socket, port)) = &options.relay
        && let Err(e) = relay::listen(*port, socket.clone())
    {
        say.line(&format!("the relay cannot listen on 127.0.0.1:{port}: {e}"));
        return failed(place, &mut say, Failure::Relay, 126);
    }
    let Some((program, rest)) = options.command.split_first() else {
        return 2;
    };
    // Started with no signal blocked (`signals::unblocked`).
    let mut command = signals::unblocked(program);
    command.args(rest).env_clear();
    for kept in ["PATH", "LANG"] {
        if let Some(value) = std::env::var_os(kept) {
            command.env(kept, value);
        }
    }
    command.envs(vars);
    let (Ok(out), Ok(err)) = (log.try_clone(), log.try_clone()) else {
        say.line("cannot give the log file to the command");
        return failed(place, &mut say, Failure::Start, 126);
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .process_group(0);
    drop(log);
    let child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            say.line(&format!("cannot run `{}`: {e}", program.to_string_lossy()));
            return failed(place, &mut say, Failure::Start, 126);
        }
    };
    let Some(leader) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) else {
        say.line("the command has no process id");
        sweep::end_all();
        return failed(place, &mut say, Failure::Start, 126);
    };
    let group = Arc::new(Group::default());
    group.set(leader.as_raw_nonzero().get());
    // Signals that came before the command started are pending, and are
    // passed on now.
    if signals::pass_on(Arc::clone(&group)).is_err() {
        say.line("cannot pass signals on: the command is ended");
        sweep::signal_all(nix::sys::signal::Signal::SIGKILL);
    }
    let deadline_hit = Arc::new(AtomicBool::new(false));
    if let Some(deadline) = options.deadline {
        let hit = Arc::clone(&deadline_hit);
        let to = Arc::clone(&group);
        let started = std::thread::Builder::new()
            .name("deadline".to_owned())
            .spawn(move || {
                std::thread::sleep(deadline);
                hit.store(true, Ordering::SeqCst);
                // Every process the shim can reach, not only the group:
                // the workload may have made groups and sessions of its
                // own, and its first process may have left its group.
                to.send(nix::sys::signal::Signal::SIGTERM);
                sweep::signal_all(nix::sys::signal::Signal::SIGTERM);
                std::thread::sleep(GRACE);
                to.send(nix::sys::signal::Signal::SIGKILL);
                sweep::signal_all(nix::sys::signal::Signal::SIGKILL);
            });
        if started.is_err() {
            say.line("cannot keep the deadline: the command is ended");
            sweep::signal_all(nix::sys::signal::Signal::SIGKILL);
        }
    }
    let ended = wait_for(leader, &group);
    // Nothing of the workload is left before the record is written: as
    // the first process, no other process of the namespace.
    sweep::end_all();
    let oom_after = oom_kills();
    let mut record = ExitRecord {
        deadline: deadline_hit.load(Ordering::SeqCst),
        oom_kills: match (oom_before, oom_after) {
            (Some(before), Some(after)) => after.saturating_sub(before),
            _ => 0,
        },
        ..ExitRecord::default()
    };
    let status = match ended {
        Some(status) => {
            record.status = status.exit_status();
            record.signal = status.terminating_signal();
            match (record.status, record.signal) {
                (Some(code), _) => u8::try_from(code).unwrap_or(1),
                (None, Some(signal)) => u8::try_from(128 + signal).unwrap_or(255),
                (None, None) => 1,
            }
        }
        None => {
            say.line("the command's end was not seen");
            1
        }
    };
    if record.deadline {
        say.line("the command was ended at its deadline");
    }
    if !init && !sweep::descendants().is_empty() {
        say.line("a process of the command could not be ended");
    }
    write_record(place, &record, &mut say);
    say.close();
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn exec_takes_its_files_a_deadline_and_a_command() {
        let read = options(
            &args(&[
                "--env",
                "/r/env",
                "--log",
                "/l",
                "--deadline",
                "60",
                "--exit",
                "/r/exit",
                "--",
                "app",
                "--",
                "x",
            ]),
            false,
        )
        .unwrap();
        assert_eq!(read.env.as_deref(), Some(Path::new("/r/env")));
        assert_eq!(read.log, Path::new("/l"));
        assert_eq!(read.deadline, Some(Duration::from_secs(60)));
        assert_eq!(read.exit.as_deref(), Some(Path::new("/r/exit")));
        assert_eq!(read.command, args(&["app", "--", "x"]));
        assert_eq!(read.relay, None);
        for bad in [
            &["--log", "/l", "--", "app"][..],
            &["--env", "/e", "--", "app"],
            &["--env", "/e", "--log", "/l", "--"],
            &["--env", "/e", "--log", "/l", "app"],
            &["--env", "e", "--log", "/l", "--", "app"],
            &["--env", "/e", "--log", "/l", "--deadline", "0", "--", "app"],
            &["--env", "/e", "--log", "/l", "--deadline", "x", "--", "app"],
            &["--env", "/e", "--env", "/e", "--log", "/l", "--", "app"],
            &["--env", "/e", "--log", "/l", "--socket", "/s", "--", "app"],
            &["--env", "/e", "--log", "--", "app"],
            &["--env", "/e", "--log", "/l", "--bogus", "1", "--", "app"],
            &[],
        ] {
            assert!(options(&args(bad), false).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn relay_takes_its_socket_and_port() {
        let read = options(
            &args(&[
                "--socket", "/b/p", "--port", "3128", "--log", "/l", "--", "uv", "sync",
            ]),
            true,
        )
        .unwrap();
        assert_eq!(read.relay, Some((PathBuf::from("/b/p"), 3128)));
        assert_eq!(read.env, None);
        for bad in [
            &["--port", "3128", "--log", "/l", "--", "uv"][..],
            &["--socket", "/s", "--log", "/l", "--", "uv"],
            &["--socket", "/s", "--port", "80", "--log", "/l", "--", "uv"],
            &["--socket", "s", "--port", "3128", "--log", "/l", "--", "uv"],
        ] {
            assert!(options(&args(bad), true).is_err(), "{bad:?}");
        }
    }
}
