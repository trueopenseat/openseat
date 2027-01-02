//! `shim selftest`: what an image is, as the Hub records it (C81).
//!
//! ```text
//! shim selftest [--out <file>] [--interpreter <path>...] [--tool <path>...]
//! shim selftest [--out <file>] --programs ...
//! ```
//!
//! The second form answers what the builds of Rust programs need to know of
//! an image: see [`crate::programs`].
//!
//! Prints one JSON object on standard output, or appends it as one line
//! to `--out`'s file (opened with `O_WRONLY | O_APPEND | O_NOFOLLOW`, as
//! `probe` does: a self-test container's log driver is `none`, so the Hub
//! reads the answer from a file of its own that the container has
//! mounted, 4.3-G). The object holds the image's `os-release`
//! (`/etc/os-release`, else `/usr/lib/os-release`; each only as a regular
//! file, not through a link, and within 10 s), the architecture, and
//! for each interpreter and tool what `<path> --version` printed (the
//! first 4 KiB of its output and error, given 10 s) and how it ended.
//! Ends with 0 when it could look; a path that does not run is a result.
//!
//! Each `--version` runs in a process group of its own, and the signals
//! the shim passes on (`signals`) go to that group while it runs. One that
//! comes between two of them is dropped. The 10 s are a limit for the
//! program's end and its output together: a program that has not ended,
//! or whose output is still held open (by a process it left behind, in
//! any group or session), when they are over is reported as not answering
//! (`"ran":false`). Whatever it started is ended after each program
//! (`sweep`).
//!
//! What may be otherwise the next time has `"undecided":true` beside it: a
//! program that did not answer in time, was ended by a signal, or could not
//! be started for want of something the host gives (memory, processes). The
//! Hub records none of it as what the image is.
//!
//! No file the self-test or a program it runs writes grows past
//! [`MAX_FILE`]: the answer's file is on the host's disk, and every program
//! here can write into it.

use crate::json;
use nix::sys::signal::Signal;
use openseat_shim::signals::{self, Group};
use openseat_shim::sweep;
use rustix::fs::{FileType, Mode, OFlags};
use rustix::process::{WaitId, WaitIdOptions};
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::Stdio;
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

/// How long a `--version` may take.
const VERSION_TIME: Duration = Duration::from_secs(10);
/// How much of its output is kept.
const VERSION_BYTES: u64 = 4096;
/// The largest file written here (`RLIMIT_FSIZE`). It is more than any
/// answer, and the image's programs cannot raise it again.
pub const MAX_FILE: u64 = 64 << 20;
/// The most keys of `os-release` printed.
const MAX_KEYS: usize = 64;

/// Reads a file of the image only if it is a regular file: opened with
/// `O_RDONLY | O_NONBLOCK | O_NOFOLLOW | O_NOCTTY`, so that a pipe or a
/// device does not block and a link is not followed, then checked with
/// `fstat`. At most `max` bytes.
fn read_regular(path: &str, max: u64) -> Option<String> {
    let flags =
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::NOCTTY | OFlags::CLOEXEC;
    let fd = rustix::fs::open(path, flags, Mode::empty()).ok()?;
    let stat = rustix::fs::fstat(&fd).ok()?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return None;
    }
    let mut text = String::new();
    std::fs::File::from(fd)
        .take(max)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

/// The image's `os-release`: `/etc/os-release`, else
/// `/usr/lib/os-release`, each only as a regular file and not through a
/// link (where `/etc/os-release` is the usual link to
/// `../usr/lib/os-release`, the second is read). Read within the same
/// limit as a `--version`; past it, nothing.
fn os_release() -> Vec<(String, String)> {
    let (send, receive) = mpsc::channel();
    let reader = std::thread::Builder::new()
        .name("os-release".to_owned())
        .spawn(move || {
            let text = ["/etc/os-release", "/usr/lib/os-release"]
                .iter()
                .find_map(|path| read_regular(path, 64 * 1024));
            let _ = send.send(text);
        });
    let text = match reader {
        Ok(_) => receive.recv_timeout(VERSION_TIME).ok().flatten(),
        Err(_) => None,
    };
    let Some(text) = text else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            let key = key.trim();
            if key.is_empty()
                || key.starts_with('#')
                || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return None;
            }
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(value);
            Some((key.to_owned(), value.to_owned()))
        })
        .take(MAX_KEYS)
        .collect()
}

/// The group signals go to; its thread starts with the first `--version`.
fn group() -> &'static Arc<Group> {
    static GROUP: OnceLock<Arc<Group>> = OnceLock::new();
    GROUP.get_or_init(|| {
        let group = Arc::new(Group::default());
        let _ = signals::pass_on(Arc::clone(&group));
        group
    })
}

/// Whether `pid` has ended, without reaping it.
fn has_ended(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return true;
    };
    !matches!(
        rustix::process::waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG,
        ),
        Ok(None)
    )
}

/// What a program of the image answered.
pub struct Said {
    /// Why it has no answer: it cannot be run, or did not end in time.
    pub failed: Option<String>,
    /// Whether this says nothing of the image: it may be otherwise the next
    /// time.
    pub undecided: bool,
    /// The status it ended with; `None` for a signal.
    pub status: Option<i32>,
    /// What it printed, the first bytes of each.
    pub out: Vec<u8>,
    pub err: Vec<u8>,
}

/// What `<path> --version` printed and how it ended.
fn version(path: &OsString) -> String {
    let shown = json::string(&path.to_string_lossy());
    let said = ask(path, &["--version"], VERSION_BYTES);
    let mut printed = said.out;
    printed.extend(said.err);
    printed.truncate(usize::try_from(VERSION_BYTES).unwrap_or(4096));
    let printed = json::string(String::from_utf8_lossy(&printed).trim());
    let undecided = undecided_field(said.undecided);
    match said.failed {
        None => format!(
            "{{\"path\":{shown},\"ran\":true,\"status\":{},\"output\":{printed}{undecided}}}",
            said.status.map_or("null".to_owned(), |c| c.to_string())
        ),
        Some(why) => format!(
            "{{\"path\":{shown},\"ran\":false,\"error\":{},\"output\":{printed}{undecided}}}",
            json::string(&why)
        ),
    }
}

/// The field of an answer that is not one about the image.
pub fn undecided_field(undecided: bool) -> &'static str {
    if undecided { ",\"undecided\":true" } else { "" }
}

/// Whether an error that kept a program from starting is the image's: the
/// file is not there, not to be run, or of no form the system runs.
fn of_the_image(errno: Option<i32>) -> bool {
    use rustix::io::Errno;
    errno.is_some_and(|errno| {
        [
            Errno::NOENT,
            Errno::NOTDIR,
            Errno::ACCESS,
            Errno::PERM,
            Errno::LOOP,
            Errno::NAMETOOLONG,
            Errno::ISDIR,
            Errno::NOEXEC,
            Errno::LIBBAD,
        ]
        .iter()
        .any(|known| known.raw_os_error() == errno)
    })
}

/// The error the shim's mode `start` said when it could not become the
/// program: its text, and its number.
fn not_started(status: Option<i32>, err: &[u8]) -> Option<(String, Option<i32>)> {
    if !matches!(status, Some(126 | 127)) {
        return None;
    }
    let text = String::from_utf8_lossy(err);
    let why = text
        .lines()
        .next()?
        .strip_prefix("openseat-shim: cannot run `")?
        .rsplit_once("`: ")?
        .1;
    let errno = why
        .rsplit_once("(os error ")
        .and_then(|(_, rest)| rest.strip_suffix(')')?.parse().ok());
    Some((why.to_owned(), errno))
}

/// Runs `path` with `args` within [`VERSION_TIME`] and keeps at most `most`
/// bytes of each of its two outputs.
pub fn ask(path: &OsStr, args: &[&str], most: u64) -> Said {
    let not_run = |e: std::io::Error| Said {
        failed: Some(e.to_string()),
        undecided: !of_the_image(e.raw_os_error()),
        status: None,
        out: Vec::new(),
        err: Vec::new(),
    };
    // A path that cannot be run is said here: started through the shim's
    // mode `start` (`signals::unblocked`), it would be a status.
    if let Err(e) = rustix::fs::access(path, rustix::fs::Access::EXEC_OK) {
        return not_run(e.into());
    }
    let child = signals::unblocked(path)
        .args(args)
        .env_clear()
        .envs(
            ["PATH", "LANG"]
                .iter()
                .filter_map(|k| Some((*k, std::env::var_os(k)?))),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(e) => return not_run(e),
    };
    // Read both, each on its own thread, so that neither pipe fills. What
    // they read comes back through a channel, so that waiting for it is
    // bounded by the same limit as waiting for the program.
    let (sent, received) = std::sync::mpsc::channel::<(usize, Vec<u8>)>();
    let take = |n: usize, pipe: Option<Box<dyn Read + Send>>| {
        let sent = sent.clone();
        let _ = std::thread::Builder::new().spawn(move || {
            let mut out = Vec::new();
            if let Some(pipe) = pipe {
                let _ = pipe.take(most).read_to_end(&mut out);
            }
            let _ = sent.send((n, out));
        });
    };
    take(
        0,
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    take(
        1,
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    drop(sent);
    let group = group();
    if let Ok(pid) = i32::try_from(child.id()) {
        group.set(pid);
    }
    // One limit for everything: the program's end and the end of its
    // output, which a process it left behind may hold open.
    let limit = Instant::now() + VERSION_TIME;
    let mut status = None;
    let mut read: [Option<Vec<u8>>; 2] = [None, None];
    let answered = loop {
        if status.is_none() && has_ended(child.id()) {
            // Cleared before the first process is reaped, so that a
            // signal never reaches a group id given to another process.
            group.clear();
            status = child.wait().ok();
        }
        let done = read.iter().all(Option::is_some);
        if status.is_some() && done {
            break true;
        }
        let now = Instant::now();
        if now >= limit {
            break false;
        }
        let wait = (limit - now).min(Duration::from_millis(20));
        if let Ok((n, out)) = received.recv_timeout(wait)
            && let Some(slot) = read.get_mut(n)
        {
            *slot = Some(out);
        }
    };
    // Everything the program started ends here, answered or not: as the
    // first process of a pid namespace every other process of it, else
    // every descendant (`sweep`).
    group.send(Signal::SIGKILL);
    group.clear();
    sweep::end_all();
    if !answered {
        let _ = child.wait();
        // The pipes are closed now that their writers are gone; what was
        // read so far is kept.
        let until = Instant::now() + Duration::from_secs(1);
        while read.iter().any(Option::is_none) {
            let now = Instant::now();
            if now >= until {
                break;
            }
            match received.recv_timeout(until - now) {
                Ok((n, out)) => {
                    if let Some(slot) = read.get_mut(n) {
                        *slot = Some(out);
                    }
                }
                Err(_) => break,
            }
        }
    }
    let [out, err] = read.map(Option::unwrap_or_default);
    let (answered, code) = match (answered, status) {
        (true, Some(status)) => (true, status.code()),
        _ => (false, None),
    };
    let (failed, undecided) = match not_started(code, &err) {
        Some((why, errno)) => (Some(why), !of_the_image(errno)),
        None if answered => (None, code.is_none()),
        None => (
            Some(format!(
                "did not answer within {} s",
                VERSION_TIME.as_secs()
            )),
            true,
        ),
    };
    Said {
        failed,
        undecided,
        status: code,
        out,
        err,
    }
}

/// Runs `selftest`.
pub fn run(args: &[OsString]) -> u8 {
    let mut interpreters = Vec::new();
    let mut tools = Vec::new();
    let mut out = None;
    let args = match args {
        [flag, file, rest @ ..] if flag == "--out" => {
            out = Some(file.clone());
            rest
        }
        _ => args,
    };
    if let [flag, rest @ ..] = args
        && flag == "--programs"
    {
        return match crate::programs::Asked::read(rest) {
            Ok(asked) => tell(out, || crate::programs::look(&asked)),
            Err(why) => {
                eprintln!("openseat-shim: {why}");
                2
            }
        };
    }
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let list = match flag.to_str() {
            Some("--interpreter") => &mut interpreters,
            Some("--tool") => &mut tools,
            _ => {
                eprintln!(
                    "openseat-shim: `selftest` takes `--out <file>` first, then `--interpreter <path>` and `--tool <path>`, not `{}`",
                    flag.to_string_lossy()
                );
                return 2;
            }
        };
        let Some(path) = it.next() else {
            eprintln!("openseat-shim: `{}` needs a path", flag.to_string_lossy());
            return 2;
        };
        list.push(path.clone());
    }
    tell(out, || {
        let release: Vec<String> = os_release()
            .iter()
            .map(|(k, v)| format!("{}:{}", json::string(k), json::string(v)))
            .collect();
        let interpreters: Vec<String> = interpreters.iter().map(version).collect();
        let tools: Vec<String> = tools.iter().map(version).collect();
        let line = format!(
            "{{\"os_release\":{{{}}},\"arch\":{},\"interpreters\":[{}],\"tools\":[{}]}}\n",
            release.join(","),
            json::string(std::env::consts::ARCH),
            interpreters.join(","),
            tools.join(",")
        );
        line.into_bytes()
    })
}

/// Sets [`MAX_FILE`] for this process and all it starts. A write past it
/// fails here instead of ending the shim: its signal is blocked.
fn bound_files() -> std::io::Result<()> {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let most = getrlimit(Resource::Fsize)
        .maximum
        .map_or(MAX_FILE, |now| now.min(MAX_FILE));
    setrlimit(
        Resource::Fsize,
        Rlimit {
            current: Some(most),
            maximum: Some(most),
        },
    )?;
    let mut signal = nix::sys::signal::SigSet::empty();
    signal.add(Signal::SIGXFSZ);
    signal.thread_block()?;
    Ok(())
}

/// Writes what `look` finds into the file `out`, or to the standard output.
fn tell(out: Option<OsString>, look: impl FnOnce() -> Vec<u8>) -> u8 {
    use std::io::Write;
    // The file is opened before anything runs, so that a wrong one ends
    // the self-test at once.
    let out = match out.as_ref().map(open_out).transpose() {
        Ok(out) => out,
        Err(e) => {
            eprintln!(
                "openseat-shim: cannot open {} for the self-test's answer: {e}",
                out.as_deref()
                    .map(|o| o.to_string_lossy())
                    .unwrap_or_default()
            );
            return 1;
        }
    };
    if let Err(e) = bound_files() {
        eprintln!("openseat-shim: cannot limit the size of the files written here: {e}");
        return 1;
    }
    // What a program leaves behind becomes this process's child, so that it
    // can be ended (`sweep`).
    sweep::become_reaper();
    let answer = look();
    let written = match out {
        Some(mut file) => file.write_all(&answer),
        None => std::io::stdout().write_all(&answer),
    };
    if let Err(e) = written {
        eprintln!("openseat-shim: cannot write the self-test's answer: {e}");
        return 1;
    }
    0
}

/// Opens `--out`'s file for appending, never following a link.
fn open_out(path: &OsString) -> std::io::Result<std::fs::File> {
    let fd = rustix::fs::open(
        path.as_os_str(),
        OFlags::WRONLY | OFlags::APPEND | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(std::fs::File::from(fd))
}
