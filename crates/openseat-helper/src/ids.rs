//! What else on the host holds a user id: processes, systemd's dynamic
//! users and accounts of the name service (C117(1), J1, J2).
//!
//! The helper gives each space, build and probe an id of
//! `isolation.uid_range`. The default range, 61184–65519, is also the
//! one systemd gives `DynamicUser=` services. So an id is in use, besides
//! what the helper's own trees and units hold, when:
//!
//! *   a process runs with it ([`Processes`]: one pass over `/proc`, every
//!     process's real, effective, saved and filesystem user and group);
//! *   systemd has given it to a dynamic user ([`dynamic_ids`]: the names
//!     of `/run/systemd/dynamic-uid/`, read without following anything);
//! *   the name service resolves it to an account the helper did not make
//!     ([`foreign_accounts`]: `getent`, so that every module of
//!     `/etc/nsswitch.conf`, `nss-systemd` among them, answers).
//!
//! The process list fails closed: when `/proc` does not show the
//! processes of other users (`hidepid=`, or a `/proc` that is not the
//! host's), nothing that needs it is done.

use openseat_types::paths::Prefix;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Where systemd records the ids it gave to dynamic users.
pub const DYNAMIC_UID_DIR: &str = "/run/systemd/dynamic-uid";

/// The program that asks the name service.
pub const GETENT: &str = "/usr/bin/getent";

/// How long the name service is given for one question.
const GETENT_WAIT: Duration = Duration::from_secs(10);

/// The most of an answer of the name service that is read: far more than
/// 64 entries of `passwd` or `group` take.
const GETENT_MAX_OUTPUT: usize = 1 << 20;

/// The processes of the host, by the ids they hold.
#[derive(Debug, Default)]
pub struct Processes {
    /// For each user or group id, every process that holds it.
    by_id: HashMap<u32, Vec<u32>>,
    /// For each supplementary group, every process that holds it. Apart
    /// from `by_id`: a group a process was given besides its own is not a user's id, but a
    /// volume's group must not be given again while one holds it.
    groups: HashMap<u32, Vec<u32>>,
    /// When each listed process started (field 22 of `/proc/<pid>/stat`,
    /// in clock ticks since boot): a pid that shows another start time
    /// later is another process.
    started: HashMap<u32, u64>,
    /// Where they were read, for [`Processes::unit_of`].
    proc_dir: std::path::PathBuf,
}

/// Where a listed process is, read after the list (C124(7), C128(8)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// It ended, no thread of it is left but a zombie, or its pid is
    /// another process's now: it runs nothing as the id and counts for
    /// nothing.
    Gone,
    /// It runs in this service.
    Unit(String),
    /// It runs, and in no service (a session, a scope, or a control
    /// group that cannot be read).
    NoUnit,
    /// Whether it runs cannot be told: a file of it cannot be read for a
    /// reason other than that it is gone (C128(9)). Refuses, as
    /// [`Place::NoUnit`] does.
    Unknown(String),
}

/// How many times [`Processes::unit_of`] reads a process again whose
/// threads end while it reads them.
const THREAD_ROUNDS: usize = 8;

/// Reads a file of `/proc` as bytes: a name may hold any byte (C128(9)).
/// `None` when the process (or thread) is gone: `ENOENT` when it was
/// reaped before the open, `ESRCH` when it went during the read.
fn read_proc(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if is_gone(&e) => Ok(None),
        Err(e) => Err(format!("`{}` cannot be read: {e}", path.display())),
    }
}

/// Whether an error of `/proc` says that the process is gone.
fn is_gone(e: &std::io::Error) -> bool {
    [rustix::io::Errno::NOENT, rustix::io::Errno::SRCH]
        .iter()
        .any(|errno| e.raw_os_error() == Some(errno.raw_os_error()))
}

/// Whether a state (field 3 of `stat`) is that of a task that ended: a
/// zombie (`Z`) or one being reaped (`X`).
fn ended(state: char) -> bool {
    matches!(state, 'Z' | 'X')
}

/// The state (field 3) and the start time (field 22) of a process or a
/// thread, from its `stat`. `Ok(None)` when it is gone; an error when it
/// cannot be read or does not read as `stat` does. The name (field 2)
/// may hold any byte, spaces and parentheses among them: the fields are
/// counted after the last `)`.
fn stat_of(task: &Path) -> Result<Option<(char, u64)>, String> {
    let path = task.join("stat");
    let Some(bytes) = read_proc(&path)? else {
        return Ok(None);
    };
    parse_stat(&bytes)
        .map(Some)
        .ok_or_else(|| format!("`{}` does not read as a process's `stat`", path.display()))
}

fn parse_stat(bytes: &[u8]) -> Option<(char, u64)> {
    let close = bytes.iter().rposition(|b| *b == b')')?;
    let rest = std::str::from_utf8(&bytes[close + 1..]).ok()?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let state = fields.first()?.chars().next()?;
    let start = fields.get(19)?.parse().ok()?;
    Some((state, start))
}

impl Processes {
    /// Reads every process of `proc_dir` once. Refuses, saying what to
    /// change, when the list cannot show other users' processes: pid 1
    /// and `parent` (the helper's parent) must both be shown with their
    /// `Uid:` lines. With `hidepid=` they are not, since the helper has no
    /// `CAP_SYS_PTRACE`.
    pub fn read(proc_dir: &Path, parent: Option<u32>) -> Result<Processes, String> {
        for pid in std::iter::once(1).chain(parent) {
            let shown = std::fs::read_to_string(proc_dir.join(pid.to_string()).join("status"))
                .is_ok_and(|status| status.lines().any(|line| line.starts_with("Uid:")));
            if !shown {
                return Err(format!(
                    "`{}` does not show process {pid}, so the helper cannot see the processes \
                     of other users and cannot tell whether an id is in use. When /proc is \
                     mounted with `hidepid=` and `gid=`, give the helper's unit that group \
                     (`SupplementaryGroups=` in a drop-in for openseat-helper.service), or \
                     mount /proc without `hidepid=`; and run the helper in the host's process \
                     namespace",
                    proc_dir.display()
                ));
            }
        }
        let mut by_id = HashMap::new();
        let mut groups: HashMap<u32, Vec<u32>> = HashMap::new();
        let mut started = HashMap::new();
        let entries = std::fs::read_dir(proc_dir)
            .map_err(|e| format!("the processes of the host cannot be listed: {e}"))?;
        for entry in entries {
            let entry =
                entry.map_err(|e| format!("the processes of the host cannot be listed: {e}"))?;
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            // A process that ended meanwhile holds nothing. One that
            // cannot be read for another reason is not skipped: the list
            // fails, and with it every check that needs it (C128(9)).
            let unreadable = |why: String| {
                format!(
                    "process {pid} cannot be read, so the helper cannot tell which ids it \
                     holds: {why}"
                )
            };
            let Some(status) = read_proc(&entry.path().join("status")).map_err(unreadable)? else {
                continue;
            };
            let Some((state, start)) = stat_of(&entry.path()).map_err(unreadable)? else {
                continue;
            };
            let status = String::from_utf8_lossy(&status);
            let mut ids = ids_of(&status)
                .ok_or_else(|| unreadable("its `status` has no `Uid:` line".into()))?;
            let mut held: BTreeSet<u32> = groups_of(&status).collect();
            // `status` shows the ids of the first thread only. Another
            // thread may run as other ids, set for that thread alone
            // (C130(3)): every thread's count when there is more than one,
            // or when the first has ended.
            if threads_of(&status).is_some_and(|threads| threads > 1) || ended(state) {
                match thread_ids(&entry.path(), pid, &mut held).map_err(unreadable)? {
                    Some(more) => ids.extend(more),
                    None => continue,
                }
            }
            started.insert(pid, start);
            for group in held {
                groups.entry(group).or_default().push(pid);
            }
            for id in ids {
                let pids: &mut Vec<u32> = by_id.entry(id).or_default();
                if !pids.contains(&pid) {
                    pids.push(pid);
                }
            }
        }
        Ok(Processes {
            by_id,
            groups,
            started,
            proc_dir: proc_dir.to_path_buf(),
        })
    }

    /// A process that runs as `id` (user or group), if one does.
    pub fn of(&self, id: u32) -> Option<u32> {
        self.all_of(id).first().copied()
    }

    /// Every process that runs as `id` (user or group).
    pub fn all_of(&self, id: u32) -> &[u32] {
        self.by_id.get(&id).map_or(&[], Vec::as_slice)
    }

    /// Where listed process `pid` runs now: the systemd unit whose
    /// control group holds a live thread of it (the last part of its line
    /// of the unified hierarchy in `cgroup` that names a service), no
    /// unit, gone, or unknown.
    ///
    /// The control group is read after the list, so the process may have
    /// ended meanwhile, or its pid may have been given to another process.
    /// Its start time is read before and after the control group, and must
    /// both times be the one the list saw; otherwise it is gone.
    ///
    /// A process is live while any thread of it is (C128(8)). The state in
    /// `/proc/<pid>/stat` is that of its first thread, which may have
    /// ended (`Z`) while others run: then the threads of `task/` are read,
    /// and the control group is taken from a live one. Only a process
    /// with no live thread is gone: a zombie runs nothing, and the kernel
    /// keeps showing the control group it ended in until it is reaped.
    /// A file that cannot be read for a reason other than that the
    /// process is gone makes it [`Place::Unknown`] (C128(9)).
    pub fn unit_of(&self, pid: u32) -> Place {
        let process = self.proc_dir.join(pid.to_string());
        let Some(&listed) = self.started.get(&pid) else {
            return Place::Gone;
        };
        for _ in 0..THREAD_ROUNDS {
            let task = match live_task(&process, pid, listed) {
                Ok(Some(task)) => task,
                Ok(None) => return Place::Gone,
                Err(why) => return Place::Unknown(why),
            };
            let text = std::fs::read(task.join("cgroup"));
            match still_live(&process, &task, listed) {
                // Still the listed process, and the thread read still
                // runs: a control group that cannot be read is no unit,
                // which refuses.
                Ok(true) => {
                    return match text
                        .ok()
                        .and_then(|text| unit_of_cgroup(&String::from_utf8_lossy(&text)))
                    {
                        Some(unit) => Place::Unit(unit),
                        None => Place::NoUnit,
                    };
                }
                // The thread ended meanwhile: another may still run.
                Ok(false) => continue,
                Err(why) => return Place::Unknown(why),
            }
        }
        Place::Unknown(format!(
            "the threads of process {pid} kept ending while the helper read them"
        ))
    }

    /// Every id some process holds.
    pub fn ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.by_id.keys().copied()
    }

    /// Every supplementary group some process holds.
    pub fn groups(&self) -> impl Iterator<Item = u32> + '_ {
        self.groups.keys().copied()
    }

    /// A process that still runs and holds `gid`, as its own group or as a
    /// supplementary one, with the place it runs in.
    pub fn holder(&self, gid: u32) -> Option<(u32, Place)> {
        self.all_of(gid)
            .iter()
            .chain(self.groups.get(&gid).into_iter().flatten())
            .map(|pid| (*pid, self.unit_of(*pid)))
            .find(|(_, place)| *place != Place::Gone)
    }
}

/// The user and group ids (real, effective, saved and of the file
/// system) of a `status` text. `None` when it has no `Uid:` line.
fn ids_of(status: &str) -> Option<Vec<u32>> {
    if !status.lines().any(|line| line.starts_with("Uid:")) {
        return None;
    }
    Some(
        status
            .lines()
            .filter_map(|line| {
                line.strip_prefix("Uid:")
                    .or_else(|| line.strip_prefix("Gid:"))
            })
            .flat_map(|ids| ids.split_whitespace().filter_map(|id| id.parse().ok()))
            .collect(),
    )
}

/// The supplementary groups of a `status` text (`Groups:`).
fn groups_of(status: &str) -> impl Iterator<Item = u32> + '_ {
    status
        .lines()
        .filter_map(|line| line.strip_prefix("Groups:"))
        .flat_map(|ids| ids.split_whitespace().filter_map(|id| id.parse().ok()))
}

/// The number of threads a `status` text gives (`Threads:`).
fn threads_of(status: &str) -> Option<u32> {
    status
        .lines()
        .find_map(|line| line.strip_prefix("Threads:"))
        .and_then(|n| n.trim().parse().ok())
}

/// The ids of every thread of `process` (pid `pid`) but the first, from
/// `task/<tid>/status`. `None` when the process is gone. A thread that is
/// gone holds nothing; one that cannot be read for another reason is an
/// error, as a process is. Their supplementary groups go to `groups`.
fn thread_ids(
    process: &Path,
    pid: u32,
    groups: &mut BTreeSet<u32>,
) -> Result<Option<Vec<u32>>, String> {
    let tasks = process.join("task");
    let entries = match std::fs::read_dir(&tasks) {
        Ok(entries) => entries,
        Err(e) if is_gone(&e) => return Ok(None),
        Err(e) => return Err(format!("`{}` cannot be read: {e}", tasks.display())),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if is_gone(&e) => return Ok(None),
            Err(e) => return Err(format!("`{}` cannot be read: {e}", tasks.display())),
        };
        let Some(tid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if tid == pid {
            continue;
        }
        let path = entry.path().join("status");
        let Some(status) = read_proc(&path)? else {
            continue;
        };
        let status = String::from_utf8_lossy(&status);
        groups.extend(groups_of(&status));
        ids.extend(
            ids_of(&status).ok_or_else(|| format!("`{}` has no `Uid:` line", path.display()))?,
        );
    }
    Ok(Some(ids))
}

/// A live task of listed process `process` (pid `pid`, started at
/// `listed`): the process itself when its first thread runs, else a live
/// thread of `task/`. `None` when the process is gone or no thread of it
/// runs.
fn live_task(process: &Path, pid: u32, listed: u64) -> Result<Option<PathBuf>, String> {
    match stat_of(process)? {
        Some((_, start)) if start != listed => return Ok(None),
        Some((state, _)) if !ended(state) => return Ok(Some(process.to_path_buf())),
        Some(_) => {}
        None => return Ok(None),
    }
    // The first thread ended: any other that runs keeps the process live.
    let tasks = process.join("task");
    let entries = match std::fs::read_dir(&tasks) {
        Ok(entries) => entries,
        Err(e) if is_gone(&e) => return Ok(None),
        Err(e) => return Err(format!("`{}` cannot be read: {e}", tasks.display())),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            // Reaped while its threads were listed (C130(6)).
            Err(e) if is_gone(&e) => return Ok(None),
            Err(e) => return Err(format!("`{}` cannot be read: {e}", tasks.display())),
        };
        let Some(tid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if tid == pid {
            continue;
        }
        let thread = entry.path();
        if let Some((state, _)) = stat_of(&thread)?
            && !ended(state)
        {
            return Ok(Some(thread));
        }
    }
    Ok(None)
}

/// Whether `task`, read by [`live_task`], still runs, and `process` is
/// still the listed one.
fn still_live(process: &Path, task: &Path, listed: u64) -> Result<bool, String> {
    match stat_of(process)? {
        Some((_, start)) if start == listed => {}
        _ => return Ok(false),
    }
    Ok(stat_of(task)?.is_some_and(|(state, _)| !ended(state)))
}

/// The service named by the unified hierarchy's line (`0::/...`) of a
/// `/proc/<pid>/cgroup` text: the last part of the path that ends in
/// `.service`.
pub fn unit_of_cgroup(text: &str) -> Option<String> {
    let path = text.lines().find_map(|line| line.strip_prefix("0::"))?;
    path.split('/')
        .rev()
        .find(|part| part.ends_with(".service"))
        .map(str::to_owned)
}

/// The ids systemd has given to dynamic users: the names of `dir` that are
/// a number, or `direct:` and a number. Nothing is opened or followed, and
/// a name of any other form counts for nothing. A missing directory means
/// none.
pub fn dynamic_ids(dir: &Path) -> Result<BTreeSet<u32>, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => {
            return Err(format!(
                "the ids systemd gave to dynamic users cannot be read from `{}`: {e}",
                dir.display()
            ));
        }
    };
    let mut ids = BTreeSet::new();
    for entry in entries {
        let entry = entry.map_err(|e| {
            format!(
                "the ids systemd gave to dynamic users cannot be read from `{}`: {e}",
                dir.display()
            )
        })?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let number = name.strip_prefix("direct:").unwrap_or(name);
        if !number.is_empty()
            && number.bytes().all(|b| b.is_ascii_digit())
            && let Ok(id) = number.parse::<u32>()
        {
            ids.insert(id);
        }
    }
    Ok(ids)
}

/// The ids of `ids` that the name service resolves to a user or a group
/// the helper did not make: whose name is not the helper's own for the id
/// (`Prefix::account_name`), so that an account of another installation
/// is foreign too (C156(4)). `getent` is the program asked (`GETENT`,
/// except in tests); its answer "not found" for some keys is no error, any
/// other failure is.
pub fn foreign_accounts(
    getent: &Path,
    prefix: &Prefix,
    ids: &[u32],
) -> Result<BTreeSet<u32>, String> {
    named_except(getent, ids, &|id, name| name == prefix.account_name(id))
}

/// The ids of `ids` that the name service resolves to any user or group.
pub fn named(getent: &Path, ids: &[u32]) -> Result<BTreeSet<u32>, String> {
    named_except(getent, ids, &|_, _| false)
}

/// The ids of `ids` that the name service resolves to a user or a group
/// `own` does not know as the helper's.
fn named_except(
    getent: &Path,
    ids: &[u32],
    own: &dyn Fn(u32, &str) -> bool,
) -> Result<BTreeSet<u32>, String> {
    let mut found = BTreeSet::new();
    if ids.is_empty() {
        return Ok(found);
    }
    for database in ["passwd", "group"] {
        let output = ask(getent, database, ids, GETENT_WAIT)?;
        for line in output.lines() {
            let mut fields = line.split(':');
            let (Some(name), Some(_), Some(id)) = (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let Ok(id) = id.parse::<u32>() else {
                continue;
            };
            if ids.contains(&id) && !own(id, name) {
                found.insert(id);
            }
        }
    }
    Ok(found)
}

/// Whether `leader`, a child of this process, has ended, and if so its
/// exit status (`None` for a signal), without reaping it: it stays a
/// zombie, holding its pid and with it its process group's number, until
/// it is waited for.
fn leader_ended(leader: rustix::process::Pid) -> std::io::Result<Option<Option<i32>>> {
    use rustix::process::{WaitId, WaitIdOptions, waitid};
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    match waitid(WaitId::Pid(leader), options)? {
        Some(status) => Ok(Some(status.exit_status())),
        None => Ok(None),
    }
}

/// Runs `getent <database> <ids>...` and returns what it printed.
///
/// The program runs in a process group of its own. Its answer is read
/// while it runs, at most [`GETENT_MAX_OUTPUT`] bytes, and only until
/// `wait` has passed: then the whole group is killed and the pipe closed,
/// so a child of `getent` that keeps the pipe open cannot hold the helper.
/// Only exit status 0 (every key found) and 2 (some not found) are an
/// answer; anything else refuses the choice of an id (C121(4)).
fn ask(getent: &Path, database: &str, ids: &[u32], wait: Duration) -> Result<String, String> {
    ask_with(
        getent,
        database,
        ids,
        wait,
        &leader_ended,
        (&leader_ended, GETENT_REAP_WAIT),
    )
}

/// How long `getent`'s first process is given to end once its group was
/// killed (C130(6)). A process in an uninterruptible wait, for example on
/// a hung network file system, does not end on `SIGKILL`: it is then left
/// unreaped rather than waited for, so that the helper's lock is not held
/// for ever. A zombie keeps its pid, so its group's number is never
/// another's.
const GETENT_REAP_WAIT: Duration = Duration::from_secs(5);

/// The end of a child, asked without reaping it: [`leader_ended`], or in
/// tests one that fails.
type LeaderEnded<'a> = dyn Fn(rustix::process::Pid) -> std::io::Result<Option<Option<i32>>> + 'a;

/// Kills `getent`'s group, then reaps its first process once `ended` shows
/// it has ended, waiting for that at most `wait`. An error says that it
/// did not end and is left unreaped.
fn end_group(
    child: &mut std::process::Child,
    group: rustix::process::Pid,
    (ended, wait): (&LeaderEnded<'_>, Duration),
) -> Result<(), String> {
    let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    let _ = child.kill();
    let deadline = Instant::now() + wait;
    loop {
        match ended(group) {
            Ok(Some(_)) => {
                // It has ended: the wait returns at once.
                let _ = child.wait();
                return Ok(());
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                return Err(format!(
                    "process {} did not end within {wait:?} after it was killed and is left \
                     unreaped",
                    child.id()
                ));
            }
            Err(e) => {
                return Err(format!(
                    "the end of process {} cannot be seen ({e}); it is left unreaped",
                    child.id()
                ));
            }
        }
    }
}

/// [`ask`], with `leader_ended` to see the end of `getent` while it runs,
/// and `reap` to see it, and how long to wait for it, once it was killed.
fn ask_with(
    getent: &Path,
    database: &str,
    ids: &[u32],
    wait: Duration,
    leader_ended: &LeaderEnded<'_>,
    reap: (&LeaderEnded<'_>, Duration),
) -> Result<String, String> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    let failed = |why: String| {
        format!(
            "the name service cannot be asked whether an id is taken (`{} {database}`): {why}",
            getent.display()
        )
    };
    let spawn = || {
        std::process::Command::new(getent)
            .arg(database)
            .args(ids.iter().map(u32::to_string))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
    };
    // "Text file busy": the program is being written (replaced by an
    // upgrade, or, in the tests, a script that another thread's child
    // still holds open for a moment). Asked again, briefly.
    let mut tries = 0;
    let mut child = loop {
        match spawn() {
            Err(e)
                if e.raw_os_error() == Some(rustix::io::Errno::TXTBSY.raw_os_error())
                    && tries < 100 =>
            {
                tries += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            other => break other.map_err(|e| failed(e.to_string()))?,
        }
    };
    let group = rustix::process::Pid::from_child(&child);
    // The group is ended while its leader is not yet reaped: a zombie
    // keeps its pid, so the group's number cannot have been given to
    // another process (C124(10)). The leader is reaped last.
    // Ends the group and says why it failed, and whether it was left.
    let end = |child: &mut std::process::Child, why: String| match end_group(child, group, reap) {
        Ok(()) => failed(why),
        Err(left) => failed(format!("{why}; {left}")),
    };
    let Some(mut stdout) = child.stdout.take() else {
        return Err(end(&mut child, "no output".into()));
    };
    if let Err(e) = rustix::io::ioctl_fionbio(&stdout, true) {
        return Err(end(&mut child, e.to_string()));
    }
    let deadline = Instant::now() + wait;
    let mut text = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut closed = false;
    let mut status = None;
    loop {
        // Everything there is to read now.
        while !closed {
            match stdout.read(&mut chunk) {
                Ok(0) => closed = true,
                Ok(n) => {
                    text.extend_from_slice(&chunk[..n]);
                    if text.len() > GETENT_MAX_OUTPUT {
                        return Err(end(
                            &mut child,
                            format!("its answer is longer than {GETENT_MAX_OUTPUT} bytes"),
                        ));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(end(&mut child, e.to_string())),
            }
        }
        if status.is_none() {
            status = match leader_ended(group) {
                Ok(status) => status,
                // Ended and reaped on this path too (C128(12)).
                Err(e) => return Err(end(&mut child, e.to_string())),
            };
        }
        if let (true, Some(code)) = (closed, status) {
            // What else of the group is left goes, then the leader is
            // reaped: it has ended, so that is at once.
            let _ = end_group(&mut child, group, reap);
            // 0: every key found; 2: some not found.
            return match code {
                Some(0) | Some(2) => Ok(String::from_utf8_lossy(&text).into_owned()),
                other => Err(failed(format!(
                    "it ended with {other:?}, which is neither \"found\" nor \"not found\""
                ))),
            };
        }
        if Instant::now() >= deadline {
            // The group goes, and the pipe is closed when `stdout` drops.
            return Err(end(
                &mut child,
                format!("no complete answer within {wait:?}; it and its children were killed"),
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    /// The host's own `/proc`: a process started as an unused user is
    /// found while it runs and not after it ended. Run as root (CI runs
    /// the helper's tests as root); it says so when it cannot.
    #[test]
    fn a_process_of_a_user_is_found_in_the_hosts_proc() {
        const NOBODY_HERE: u32 = 65_533;
        let proc_dir = Path::new("/proc");
        let parent = rustix::process::getppid().map(|p| p.as_raw_nonzero().get() as u32);
        if !rustix::process::geteuid().is_root() {
            assert!(
                std::env::var_os("OPENSEAT_TEST_AS_ROOT").is_none(),
                "the scan of the host's /proc needs root and OPENSEAT_TEST_AS_ROOT is set"
            );
            eprintln!("SKIPPED (needs root): starting a process as another user");
            return;
        }
        let before = Processes::read(proc_dir, parent).unwrap();
        assert_eq!(before.of(NOBODY_HERE), None);
        assert!(before.of(0).is_some(), "root's processes are seen");
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .uid(NOBODY_HERE)
            .gid(NOBODY_HERE)
            .spawn()
            .unwrap();
        let during = Processes::read(proc_dir, parent).unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(during.of(NOBODY_HERE), Some(child.id()));
        assert!(during.ids().any(|id| id == NOBODY_HERE));
        let after = Processes::read(proc_dir, parent).unwrap();
        assert_eq!(after.of(NOBODY_HERE), None);
    }

    /// A `/proc` that does not show pid 1 or the helper's parent is a
    /// `/proc` that hides other users: the scan refuses (J2).
    #[test]
    fn a_proc_that_hides_other_users_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let plant = |pid: u32| plant(dir.path(), pid, 0, 'S', 100, None);
        let error = Processes::read(dir.path(), Some(77)).unwrap_err();
        assert!(
            error.contains("process 1") && error.contains("hidepid"),
            "{error}"
        );
        // What to do where `gid=` names a group (C124(12)).
        assert!(error.contains("SupplementaryGroups="), "{error}");
        plant(1);
        let error = Processes::read(dir.path(), Some(77)).unwrap_err();
        assert!(error.contains("process 77"), "{error}");
        plant(77);
        let seen = Processes::read(dir.path(), Some(77)).unwrap();
        assert!(matches!(seen.of(0), Some(1 | 77)));
        // A status without its `Uid:` line, as a hidden one reads.
        std::fs::write(dir.path().join("1/status"), "Name:\tx\n").unwrap();
        assert!(Processes::read(dir.path(), Some(77)).is_err());
    }

    /// A process in a stand-in `/proc`: its `status` (user `uid`), its
    /// `stat` (state and start time) and, if given, its control group.
    fn plant(proc_dir: &Path, pid: u32, uid: u32, state: char, start: u64, unit: Option<&str>) {
        let dir = proc_dir.join(pid.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("status"),
            format!("Name:\tx\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\nGid:\t0\t0\t0\t0\n"),
        )
        .unwrap();
        // The name holds a space and a parenthesis, as a name may.
        std::fs::write(
            dir.join("stat"),
            format!("{pid} (a (b) c) {state} 1 {pid} {pid} 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0\n"),
        )
        .unwrap();
        if let Some(unit) = unit {
            std::fs::write(dir.join("cgroup"), format!("0::/system.slice/{unit}\n")).unwrap();
        }
    }

    /// The control group is read after the list: a process that ended,
    /// became a zombie or whose pid was given to another process meanwhile
    /// is gone, not "in no unit" (C124(7)).
    #[test]
    fn a_process_that_ends_after_the_list_is_gone_not_in_no_unit() {
        const UID: u32 = 61184;
        let dir = tempfile::tempdir().unwrap();
        let proc_dir = dir.path();
        plant(proc_dir, 1, 0, 'S', 1, None);
        for pid in [10, 11, 12, 13, 14, 15] {
            plant(
                proc_dir,
                pid,
                UID,
                'S',
                500 + u64::from(pid),
                Some("web.service"),
            );
        }
        plant(proc_dir, 16, UID, 'S', 516, None);
        let listed = Processes::read(proc_dir, None).unwrap();
        let mut pids = listed.all_of(UID).to_vec();
        pids.sort_unstable();
        assert_eq!(pids, [10, 11, 12, 13, 14, 15, 16]);
        assert_eq!(listed.unit_of(10), Place::Unit("web.service".into()));
        assert_eq!(listed.unit_of(16), Place::NoUnit);
        // Ended: nothing of it is left.
        std::fs::remove_dir_all(proc_dir.join("11")).unwrap();
        assert_eq!(listed.unit_of(11), Place::Gone);
        // Ended, and its pid given to a process of another unit.
        plant(proc_dir, 12, UID, 'S', 9_000, Some("other.service"));
        assert_eq!(listed.unit_of(12), Place::Gone);
        // A zombie, whatever its control group shows.
        plant(proc_dir, 13, UID, 'Z', 513, None);
        assert_eq!(listed.unit_of(13), Place::Gone);
        // Its control group gone, its `stat` still there for a moment.
        std::fs::remove_file(proc_dir.join("14/cgroup")).unwrap();
        std::fs::remove_file(proc_dir.join("14/stat")).unwrap();
        assert_eq!(listed.unit_of(14), Place::Gone);
        // Not listed at all.
        assert_eq!(listed.unit_of(99), Place::Gone);
        // A control group that cannot be read, of the same process: no
        // unit, which refuses.
        std::fs::remove_file(proc_dir.join("15/cgroup")).unwrap();
        assert_eq!(listed.unit_of(15), Place::NoUnit);
    }

    /// A process that ends while its control group is read is gone: the
    /// text read then is a dead task's, so the start time and state are
    /// checked again after it (C124(7)). The stand-in `cgroup` is a pipe,
    /// so the process "ends" between the open and the text.
    #[test]
    fn a_process_that_ends_while_its_control_group_is_read_is_gone() {
        const UID: u32 = 61184;
        let dir = tempfile::tempdir().unwrap();
        let proc_dir = dir.path();
        plant(proc_dir, 1, 0, 'S', 1, None);
        plant(proc_dir, 20, UID, 'S', 520, None);
        let process = proc_dir.join("20");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            process.join("cgroup"),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_bits_truncate(0o600),
            0,
        )
        .unwrap();
        let listed = Processes::read(proc_dir, None).unwrap();
        assert_eq!(listed.all_of(UID), [20]);
        let place = std::thread::scope(|scope| {
            scope.spawn(|| {
                // Opens once the reader has opened it.
                let mut pipe = std::fs::OpenOptions::new()
                    .write(true)
                    .open(process.join("cgroup"))
                    .unwrap();
                plant(proc_dir, 20, UID, 'Z', 520, None);
                std::io::Write::write_all(&mut pipe, b"0::/system.slice/web.service\n").unwrap();
            });
            listed.unit_of(20)
        });
        assert_eq!(place, Place::Gone);
    }

    /// A thread of a planted process, in its `task/` directory: its
    /// `stat` (state) and, if given, its control group.
    fn plant_thread(proc_dir: &Path, pid: u32, tid: u32, state: char, unit: Option<&str>) {
        let dir = proc_dir.join(format!("{pid}/task/{tid}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("stat"),
            format!(
                "{tid} (worker) {state} 1 {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 2 0 {tid} 0 0\n"
            ),
        )
        .unwrap();
        if let Some(unit) = unit {
            std::fs::write(dir.join("cgroup"), format!("0::/system.slice/{unit}\n")).unwrap();
        }
    }

    /// A process whose first thread ended while another runs is live; its
    /// control group is the live thread's. Only a process with no live
    /// thread is gone (C128(8)).
    #[test]
    fn a_process_whose_first_thread_ended_is_live_while_another_runs() {
        const UID: u32 = 61184;
        let dir = tempfile::tempdir().unwrap();
        let proc_dir = dir.path();
        plant(proc_dir, 1, 0, 'S', 1, None);
        // The first thread a zombie that shows its old control group; the
        // second runs in another unit.
        plant(proc_dir, 30, UID, 'Z', 530, Some("old.service"));
        plant_thread(proc_dir, 30, 30, 'Z', Some("old.service"));
        plant_thread(proc_dir, 30, 31, 'S', Some("other.service"));
        // The same, the live thread in no unit.
        plant(proc_dir, 32, UID, 'Z', 532, None);
        plant_thread(proc_dir, 32, 32, 'Z', None);
        plant_thread(proc_dir, 32, 33, 'R', None);
        // Every thread ended.
        plant(proc_dir, 34, UID, 'Z', 534, Some("old.service"));
        plant_thread(proc_dir, 34, 34, 'Z', None);
        plant_thread(proc_dir, 34, 35, 'X', Some("other.service"));
        let listed = Processes::read(proc_dir, None).unwrap();
        let mut pids = listed.all_of(UID).to_vec();
        pids.sort_unstable();
        assert_eq!(pids, [30, 32, 34]);
        assert_eq!(listed.unit_of(30), Place::Unit("other.service".into()));
        assert_eq!(listed.unit_of(32), Place::NoUnit);
        assert_eq!(listed.unit_of(34), Place::Gone);
        // The live thread ends too: gone.
        plant_thread(proc_dir, 30, 31, 'Z', Some("other.service"));
        assert_eq!(listed.unit_of(30), Place::Gone);
    }

    /// The first thread ends while its control group is read and another
    /// runs on: the control group is read again, from that one.
    #[test]
    fn a_first_thread_that_ends_while_it_is_read_leaves_its_process_live() {
        const UID: u32 = 61184;
        let dir = tempfile::tempdir().unwrap();
        let proc_dir = dir.path();
        plant(proc_dir, 1, 0, 'S', 1, None);
        plant(proc_dir, 40, UID, 'S', 540, None);
        plant_thread(proc_dir, 40, 40, 'S', None);
        plant_thread(proc_dir, 40, 41, 'S', Some("other.service"));
        let process = proc_dir.join("40");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            process.join("cgroup"),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_bits_truncate(0o600),
            0,
        )
        .unwrap();
        let listed = Processes::read(proc_dir, None).unwrap();
        let place = std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut pipe = std::fs::OpenOptions::new()
                    .write(true)
                    .open(process.join("cgroup"))
                    .unwrap();
                plant(proc_dir, 40, UID, 'Z', 540, None);
                plant_thread(proc_dir, 40, 40, 'Z', None);
                std::io::Write::write_all(&mut pipe, b"0::/system.slice/old.service\n").unwrap();
            });
            listed.unit_of(40)
        });
        assert_eq!(place, Place::Unit("other.service".into()));
    }

    /// A thread's `status`, in a planted process's `task/` directory.
    fn plant_thread_status(proc_dir: &Path, pid: u32, tid: u32, uid: u32) {
        let dir = proc_dir.join(format!("{pid}/task/{tid}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("status"),
            format!("Name:\tworker\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\nGid:\t0\t0\t0\t0\n"),
        )
        .unwrap();
    }

    /// Every thread's ids count: a thread that runs as an id holds it,
    /// whatever the first thread runs as (C130(3)). A thread that is gone
    /// holds nothing; one that cannot be read fails the list.
    #[test]
    fn a_thread_that_runs_as_another_id_holds_that_id() {
        const UID: u32 = 61184;
        let dir = tempfile::tempdir().unwrap();
        let proc_dir = dir.path();
        plant(proc_dir, 1, 0, 'S', 1, None);
        // The first thread runs as root, the second as UID.
        plant(proc_dir, 70, 0, 'S', 570, Some("other.service"));
        let status = proc_dir.join("70/status");
        let text = std::fs::read_to_string(&status).unwrap();
        std::fs::write(&status, format!("{text}Threads:\t2\n")).unwrap();
        plant_thread_status(proc_dir, 70, 70, 0);
        plant_thread_status(proc_dir, 70, 71, UID);
        let listed = Processes::read(proc_dir, None).unwrap();
        assert_eq!(listed.all_of(UID), [70]);
        assert!(listed.all_of(0).contains(&70));
        assert_eq!(listed.unit_of(70), Place::Unit("other.service".into()));
        // The first thread ended, and the other runs as UID.
        plant(proc_dir, 72, 0, 'Z', 572, None);
        plant_thread_status(proc_dir, 72, 73, UID);
        let listed = Processes::read(proc_dir, None).unwrap();
        let mut pids = listed.all_of(UID).to_vec();
        pids.sort_unstable();
        assert_eq!(pids, [70, 72]);
        // A thread that ended meanwhile holds nothing.
        std::fs::remove_file(proc_dir.join("70/task/71/status")).unwrap();
        let listed = Processes::read(proc_dir, None).unwrap();
        assert_eq!(listed.all_of(UID), [72]);
        // A thread that cannot be read fails the list, as a process does.
        std::fs::create_dir(proc_dir.join("70/task/71/status")).unwrap();
        let error = Processes::read(proc_dir, None).unwrap_err();
        assert!(error.contains("process 70 cannot be read"), "{error}");
    }

    /// The files of `/proc` are read as bytes: a process whose name is
    /// not text is listed, and its place is read (C128(9)).
    #[test]
    fn a_process_with_a_name_that_is_not_text_is_listed() {
        const UID: u32 = 61184;
        let dir = tempfile::tempdir().unwrap();
        let proc_dir = dir.path();
        plant(proc_dir, 1, 0, 'S', 1, None);
        plant(proc_dir, 50, UID, 'S', 550, Some("web.service"));
        let process = proc_dir.join("50");
        // As the kernel prints a name set with `prctl(PR_SET_NAME)`:
        // raw in `stat`, and bytes of 0x80 and above raw in `status`.
        let mut status = b"Name:\t\xff\xfe)\n".to_vec();
        status.extend_from_slice(
            format!("Uid:\t{UID}\t{UID}\t{UID}\t{UID}\nGid:\t0\t0\t0\t0\n").as_bytes(),
        );
        std::fs::write(process.join("status"), status).unwrap();
        let mut stat = b"50 (\xff\xfe) ) S".to_vec();
        stat.extend_from_slice(b" 1 50 50 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 550 0 0\n");
        std::fs::write(process.join("stat"), stat).unwrap();
        let listed = Processes::read(proc_dir, None).unwrap();
        assert_eq!(listed.all_of(UID), [50]);
        assert!(listed.ids().any(|id| id == UID));
        assert_eq!(listed.unit_of(50), Place::Unit("web.service".into()));
    }

    /// A listed process whose files cannot be read for a reason other
    /// than that it is gone is not skipped: the list fails, or its place
    /// is unknown, and either refuses (C128(9)).
    #[test]
    fn a_process_that_cannot_be_read_is_not_skipped() {
        const UID: u32 = 61184;
        let dir = tempfile::tempdir().unwrap();
        let proc_dir = dir.path();
        plant(proc_dir, 1, 0, 'S', 1, None);
        plant(proc_dir, 60, UID, 'S', 560, None);
        let process = proc_dir.join("60");
        // Gone between the list of names and the read: skipped.
        std::fs::create_dir(proc_dir.join("61")).unwrap();
        assert_eq!(Processes::read(proc_dir, None).unwrap().all_of(UID), [60]);
        // A `status` that cannot be read (here: a directory, `EISDIR`).
        std::fs::remove_file(process.join("status")).unwrap();
        std::fs::create_dir(process.join("status")).unwrap();
        let error = Processes::read(proc_dir, None).unwrap_err();
        assert!(error.contains("process 60 cannot be read"), "{error}");
        std::fs::remove_dir(process.join("status")).unwrap();
        // A `stat` that cannot be read, or does not read as one.
        plant(proc_dir, 60, UID, 'S', 560, None);
        std::fs::remove_file(process.join("stat")).unwrap();
        std::fs::create_dir(process.join("stat")).unwrap();
        let error = Processes::read(proc_dir, None).unwrap_err();
        assert!(error.contains("process 60 cannot be read"), "{error}");
        std::fs::remove_dir(process.join("stat")).unwrap();
        std::fs::write(process.join("stat"), "60 (x S 1\n").unwrap();
        let error = Processes::read(proc_dir, None).unwrap_err();
        assert!(error.contains("process 60 cannot be read"), "{error}");
        // A `status` without its `Uid:` line.
        plant(proc_dir, 60, UID, 'S', 560, None);
        std::fs::write(process.join("status"), "Name:\tx\n").unwrap();
        let error = Processes::read(proc_dir, None).unwrap_err();
        assert!(error.contains("process 60 cannot be read"), "{error}");
        // Listed, then its `stat` cannot be read: unknown.
        plant(proc_dir, 60, UID, 'S', 560, None);
        let listed = Processes::read(proc_dir, None).unwrap();
        std::fs::remove_file(process.join("stat")).unwrap();
        std::fs::create_dir(process.join("stat")).unwrap();
        assert!(matches!(listed.unit_of(60), Place::Unknown(_)));
        std::fs::remove_dir(process.join("stat")).unwrap();
        // Its first thread ended, and the `stat` of another cannot be read.
        plant(proc_dir, 60, UID, 'Z', 560, None);
        plant_thread(proc_dir, 60, 62, 'S', None);
        std::fs::remove_file(process.join("task/62/stat")).unwrap();
        std::fs::create_dir(process.join("task/62/stat")).unwrap();
        assert!(matches!(listed.unit_of(60), Place::Unknown(_)));
    }

    #[test]
    fn the_ids_of_dynamic_users_are_read_from_names_alone() {
        let dir = tempfile::tempdir().unwrap();
        assert!(dynamic_ids(&dir.path().join("absent")).unwrap().is_empty());
        std::fs::write(dir.path().join("61190"), b"").unwrap();
        std::os::unix::fs::symlink("not-a-file", dir.path().join("direct:61191")).unwrap();
        // Hostile entries: a link with a number for a name, pointing
        // anywhere, is a name; names of other forms are nothing.
        std::os::unix::fs::symlink("/etc/passwd", dir.path().join("61192")).unwrap();
        std::os::unix::fs::symlink("61193", dir.path().join("x61193")).unwrap();
        std::fs::write(dir.path().join("direct:"), b"").unwrap();
        std::fs::write(dir.path().join("-1"), b"").unwrap();
        std::fs::write(dir.path().join("99999999999"), b"").unwrap();
        std::fs::create_dir(dir.path().join("61194x")).unwrap();
        assert_eq!(
            dynamic_ids(dir.path()).unwrap(),
            [61190, 61191, 61192].into()
        );
    }

    /// The real name service: root is an account the helper did not make.
    #[test]
    fn the_name_service_names_accounts_the_helper_did_not_make() {
        if !Path::new(GETENT).exists() {
            eprintln!("SKIPPED: no {GETENT}");
            return;
        }
        let foreign =
            foreign_accounts(Path::new(GETENT), &Prefix::default(), &[0, 4_000_000_000]).unwrap();
        assert_eq!(foreign, [0].into());
        assert!(
            foreign_accounts(Path::new("/nonexistent/getent"), &Prefix::default(), &[0]).is_err()
        );
    }

    /// A fake `getent` in a directory of its own.
    fn script(dir: &Path, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("getent");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A child of `getent` that keeps the pipe open cannot hold the
    /// helper: at the time limit the whole group is killed (C121(4)).
    #[test]
    fn a_child_that_keeps_the_answer_open_is_killed_at_the_time_limit() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child");
        let getent = script(
            dir.path(),
            &format!(
                "sleep 60 &\necho $! > '{}'\necho 'x:x:61184:61184::/:/bin/sh'\nexit 0",
                pid_file.display()
            ),
        );
        let started = Instant::now();
        let error = ask(&getent, "passwd", &[61184], Duration::from_secs(1)).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5), "{error}");
        assert!(error.contains("no complete answer"), "{error}");
        let child = std::fs::read_to_string(&pid_file).unwrap();
        let gone = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            std::fs::read_to_string(format!("/proc/{}/stat", child.trim()))
                .map_or(true, |stat| stat.contains(") Z "))
        });
        assert!(gone, "the child {child} of getent still runs");
    }

    /// The leader of `getent`'s group is seen to end without being reaped,
    /// so that the group is ended while its number is still the leader's
    /// (C124(10)).
    #[test]
    fn the_end_of_the_leader_is_seen_without_reaping_it() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 3"])
            .spawn()
            .unwrap();
        let pid = rustix::process::Pid::from_child(&child);
        let mut ended = None;
        for _ in 0..500 {
            ended = leader_ended(pid).unwrap();
            if ended.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(ended, Some(Some(3)));
        // Asked again: still there to be asked about, a zombie.
        assert_eq!(leader_ended(pid).unwrap(), Some(Some(3)));
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap();
        assert!(stat.contains(") Z "), "{stat}");
        assert_eq!(child.wait().unwrap().code(), Some(3));
    }

    /// When the end of `getent` cannot be asked, its group is ended and
    /// its leader reaped all the same (C128(12)).
    #[test]
    fn a_failed_wait_for_getent_ends_its_group_and_reaps_it() {
        let dir = tempfile::tempdir().unwrap();
        let child_file = dir.path().join("child");
        let leader_file = dir.path().join("leader");
        let getent = script(
            dir.path(),
            &format!(
                "sleep 60 >/dev/null 2>&1 &\necho $! > '{}'\necho $$ > '{}'\nexec sleep 60 >/dev/null",
                child_file.display(),
                leader_file.display()
            ),
        );
        let failing = |_: rustix::process::Pid| -> std::io::Result<Option<Option<i32>>> {
            // Once the script has said who it is.
            for _ in 0..500 {
                if std::fs::read_to_string(&leader_file).is_ok_and(|t| t.ends_with('\n')) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(std::io::Error::other("no answer from waitid"))
        };
        let error = ask_with(
            &getent,
            "passwd",
            &[61184],
            Duration::from_secs(10),
            &failing,
            (&leader_ended, GETENT_REAP_WAIT),
        )
        .unwrap_err();
        assert!(error.contains("no answer from waitid"), "{error}");
        let leader: i32 = std::fs::read_to_string(&leader_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // Reaped: it is no child of this process any more.
        let asked = rustix::process::waitid(
            rustix::process::WaitId::Pid(rustix::process::Pid::from_raw(leader).unwrap()),
            rustix::process::WaitIdOptions::EXITED | rustix::process::WaitIdOptions::NOHANG,
        );
        assert_eq!(
            asked.err(),
            Some(rustix::io::Errno::CHILD),
            "leader {leader}"
        );
        let child = std::fs::read_to_string(&child_file).unwrap();
        let gone = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            std::fs::read_to_string(format!("/proc/{}/stat", child.trim()))
                .map_or(true, |stat| stat.contains(") Z "))
        });
        assert!(gone, "the child {child} of getent still runs");
    }

    /// A `getent` that does not end once killed (as one in an
    /// uninterruptible wait would not) is waited for only so long, and is
    /// then left unreaped, with the failure saying so (C130(6)).
    #[test]
    fn a_getent_that_does_not_end_when_killed_is_not_waited_for_without_end() {
        let dir = tempfile::tempdir().unwrap();
        let leader_file = dir.path().join("leader");
        let getent = script(
            dir.path(),
            &format!(
                "echo $$ > '{}'\nexec sleep 60 >/dev/null",
                leader_file.display()
            ),
        );
        // As the kernel would show a process that does not die.
        let never = |_: rustix::process::Pid| -> std::io::Result<Option<Option<i32>>> { Ok(None) };
        let (sent, answered) = std::sync::mpsc::channel();
        let started = Instant::now();
        std::thread::spawn(move || {
            let _ = sent.send(ask_with(
                &getent,
                "passwd",
                &[61184],
                Duration::from_millis(300),
                &leader_ended,
                (&never, Duration::from_millis(400)),
            ));
        });
        let error = answered
            .recv_timeout(Duration::from_secs(10))
            .expect("the wait for the killed getent did not end")
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(error.contains("left unreaped"), "{error}");
        // It was killed for real: reaped here.
        let leader: i32 = std::fs::read_to_string(&leader_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let _ = rustix::process::waitpid(
            Some(rustix::process::Pid::from_raw(leader).unwrap()),
            rustix::process::WaitOptions::empty(),
        );
    }

    /// What is left of `getent`'s group when it answered is ended with it.
    #[test]
    fn what_getent_leaves_running_is_ended_with_its_answer() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("child");
        let getent = script(
            dir.path(),
            &format!(
                "sleep 60 >/dev/null 2>&1 &\necho $! > '{}'\nexit 2",
                pid_file.display()
            ),
        );
        assert_eq!(
            ask(&getent, "passwd", &[61184], Duration::from_secs(10)).unwrap(),
            ""
        );
        let child = std::fs::read_to_string(&pid_file).unwrap();
        let gone = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            std::fs::read_to_string(format!("/proc/{}/stat", child.trim()))
                .map_or(true, |stat| stat.contains(") Z "))
        });
        assert!(gone, "the child {child} of getent still runs");
    }

    /// An answer is read only up to a bound, and a status that is neither
    /// "found" nor "not found" refuses (C121(4)).
    #[test]
    fn a_long_answer_or_an_unknown_status_refuses_the_choice() {
        let dir = tempfile::tempdir().unwrap();
        let getent = script(dir.path(), "exec yes 'x:x:61184:61184::/:/bin/sh'");
        let error = ask(&getent, "passwd", &[61184], Duration::from_secs(10)).unwrap_err();
        assert!(error.contains("longer than"), "{error}");
        for status in [1, 3, 127] {
            let dir = tempfile::tempdir().unwrap();
            let getent = script(dir.path(), &format!("exit {status}"));
            let error = foreign_accounts(&getent, &Prefix::default(), &[61184]).unwrap_err();
            assert!(error.contains("neither"), "{status}: {error}");
        }
        for status in [0, 2] {
            let dir = tempfile::tempdir().unwrap();
            let getent = script(dir.path(), &format!("exit {status}"));
            assert_eq!(
                foreign_accounts(&getent, &Prefix::default(), &[61184]).unwrap(),
                BTreeSet::new()
            );
        }
    }

    /// C156(4): the account of another prefix is not this helper's name
    /// for the id, so the id is foreign to it, and to the other the same.
    #[test]
    fn an_account_of_another_prefix_is_foreign() {
        let dir = tempfile::tempdir().unwrap();
        let getent = script(
            dir.path(),
            "case $1 in passwd) echo 'openseat-ns-t-u61184:x:61184:61184::/:/bin/false';; \
             group) echo 'openseat-u61185:x:61185:61185';; esac",
        );
        let mine = Prefix::default();
        let theirs = Prefix::new(Some("t")).unwrap();
        assert_eq!(
            foreign_accounts(&getent, &mine, &[61184, 61185]).unwrap(),
            BTreeSet::from([61184])
        );
        assert_eq!(
            foreign_accounts(&getent, &theirs, &[61184, 61185]).unwrap(),
            BTreeSet::from([61185])
        );
    }

    #[test]
    fn the_unit_of_a_process_is_read_from_its_control_group() {
        let unified = "0::/system.slice/openseat-i-abc.service\n";
        assert_eq!(
            unit_of_cgroup(unified).as_deref(),
            Some("openseat-i-abc.service")
        );
        let nested = "0::/system.slice/openseat-r-x.service/payload\n";
        assert_eq!(
            unit_of_cgroup(nested).as_deref(),
            Some("openseat-r-x.service")
        );
        // A user's manager is a service too; the unit is the innermost.
        let managed = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/web.service\n";
        assert_eq!(unit_of_cgroup(managed).as_deref(), Some("web.service"));
        assert_eq!(unit_of_cgroup("0::/user.slice/session-3.scope\n"), None);
        assert_eq!(unit_of_cgroup("12:pids:/x.service\n"), None);
    }
}
