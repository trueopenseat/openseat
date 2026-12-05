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

use crate::users;
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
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
    /// When each listed process started (field 22 of `/proc/<pid>/stat`,
    /// in clock ticks since boot): a pid that shows another start time
    /// later is another process.
    started: HashMap<u32, u64>,
    /// Where they were read, for [`Processes::unit_of`].
    proc_dir: std::path::PathBuf,
}

/// Where a listed process is, read after the list (C124(7)).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// It ended, is a zombie, or its pid is another process's now: it
    /// runs nothing as the id and counts for nothing.
    Gone,
    /// It runs in this service.
    Unit(String),
    /// It runs, and in no service (a session, a scope, or a control
    /// group that cannot be read).
    NoUnit,
}

/// The state (field 3) and the start time (field 22) of a process, from
/// `/proc/<pid>/stat`. `None` when the process is gone. The name (field
/// 2) may hold spaces and parentheses: the fields are counted after the
/// last `)`.
fn stat_of(process: &Path) -> Option<(char, u64)> {
    let text = std::fs::read_to_string(process.join("stat")).ok()?;
    let (_, rest) = text.rsplit_once(')')?;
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
            // A process that ended meanwhile holds nothing.
            let Ok(status) = std::fs::read_to_string(entry.path().join("status")) else {
                continue;
            };
            let Some((_, start)) = stat_of(&entry.path()) else {
                continue;
            };
            started.insert(pid, start);
            for line in status.lines() {
                let Some(ids) = line
                    .strip_prefix("Uid:")
                    .or_else(|| line.strip_prefix("Gid:"))
                else {
                    continue;
                };
                for id in ids.split_whitespace().filter_map(|id| id.parse().ok()) {
                    let pids: &mut Vec<u32> = by_id.entry(id).or_default();
                    if !pids.contains(&pid) {
                        pids.push(pid);
                    }
                }
            }
        }
        Ok(Processes {
            by_id,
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
    /// control group holds it (the last part of its line of the unified
    /// hierarchy in `/proc/<pid>/cgroup` that names a service), no unit,
    /// or gone.
    ///
    /// The control group is read after the list, so the process may have
    /// ended meanwhile, or its pid may have been given to another process.
    /// Its start time is read before and after the control group, and must
    /// both times be the one the list saw; otherwise it is gone. A zombie
    /// (state `Z` or `X`) is gone too: it runs nothing, and the kernel
    /// keeps showing the control group it ended in until it is reaped.
    pub fn unit_of(&self, pid: u32) -> Place {
        let process = self.proc_dir.join(pid.to_string());
        let Some(&listed) = self.started.get(&pid) else {
            return Place::Gone;
        };
        let same = || {
            stat_of(&process)
                .is_some_and(|(state, start)| start == listed && !matches!(state, 'Z' | 'X'))
        };
        if !same() {
            return Place::Gone;
        }
        let text = std::fs::read_to_string(process.join("cgroup"));
        if !same() {
            return Place::Gone;
        }
        // Still the listed process: a control group that cannot be read
        // is no unit, which refuses.
        match text.ok().as_deref().and_then(unit_of_cgroup) {
            Some(unit) => Place::Unit(unit),
            None => Place::NoUnit,
        }
    }

    /// Every id some process holds.
    pub fn ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.by_id.keys().copied()
    }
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
/// the helper did not make (whose name is not `users::account_name`).
/// `getent` is the program asked (`GETENT`, except in tests); its answer
/// "not found" for some keys is no error, any other failure is.
pub fn foreign_accounts(getent: &Path, ids: &[u32]) -> Result<BTreeSet<u32>, String> {
    let mut foreign = BTreeSet::new();
    if ids.is_empty() {
        return Ok(foreign);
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
            if ids.contains(&id) && name != users::account_name(id) {
                foreign.insert(id);
            }
        }
    }
    Ok(foreign)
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
    let end = |child: &mut std::process::Child| {
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        let _ = child.kill();
        let _ = child.wait();
    };
    let Some(mut stdout) = child.stdout.take() else {
        end(&mut child);
        return Err(failed("no output".into()));
    };
    if let Err(e) = rustix::io::ioctl_fionbio(&stdout, true) {
        end(&mut child);
        return Err(failed(e.to_string()));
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
                        end(&mut child);
                        return Err(failed(format!(
                            "its answer is longer than {GETENT_MAX_OUTPUT} bytes"
                        )));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    end(&mut child);
                    return Err(failed(e.to_string()));
                }
            }
        }
        if status.is_none() {
            status = leader_ended(group).map_err(|e| failed(e.to_string()))?;
        }
        if let (true, Some(code)) = (closed, status) {
            // What else of the group is left goes, then the leader is
            // reaped.
            end(&mut child);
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
            end(&mut child);
            return Err(failed(format!(
                "no complete answer within {wait:?}; it and its children were killed"
            )));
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
        let foreign = foreign_accounts(Path::new(GETENT), &[0, 4_000_000_000]).unwrap();
        assert_eq!(foreign, [0].into());
        assert!(foreign_accounts(Path::new("/nonexistent/getent"), &[0]).is_err());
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
            let error = foreign_accounts(&getent, &[61184]).unwrap_err();
            assert!(error.contains("neither"), "{status}: {error}");
        }
        for status in [0, 2] {
            let dir = tempfile::tempdir().unwrap();
            let getent = script(dir.path(), &format!("exit {status}"));
            assert_eq!(
                foreign_accounts(&getent, &[61184]).unwrap(),
                BTreeSet::new()
            );
        }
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
