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

/// The processes of the host, by the ids they hold.
#[derive(Debug, Default)]
pub struct Processes {
    /// For each user or group id, one process that holds it.
    by_id: HashMap<u32, u32>,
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
                     of other users and cannot tell whether an id is in use. Mount /proc \
                     without `hidepid=` (and without `subset=pid`), and run the helper in the \
                     host's process namespace",
                    proc_dir.display()
                ));
            }
        }
        let mut by_id = HashMap::new();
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
            for line in status.lines() {
                let Some(ids) = line
                    .strip_prefix("Uid:")
                    .or_else(|| line.strip_prefix("Gid:"))
                else {
                    continue;
                };
                for id in ids.split_whitespace().filter_map(|id| id.parse().ok()) {
                    by_id.entry(id).or_insert(pid);
                }
            }
        }
        Ok(Processes { by_id })
    }

    /// A process that runs as `id` (user or group), if one does.
    pub fn of(&self, id: u32) -> Option<u32> {
        self.by_id.get(&id).copied()
    }

    /// Every id some process holds.
    pub fn ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.by_id.keys().copied()
    }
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
        let output = ask(getent, database, ids)?;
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

/// Runs `getent <database> <ids>...` and returns what it printed.
fn ask(getent: &Path, database: &str, ids: &[u32]) -> Result<String, String> {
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
    // The answer is read while the program runs, so that a long one
    // cannot block it on a full pipe.
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| failed("no output".into()))?;
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut stdout, &mut text);
        text
    });
    let deadline = Instant::now() + GETENT_WAIT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(failed(format!("no answer within {GETENT_WAIT:?}")));
            }
        }
    };
    let text = reader.join().unwrap_or_default();
    // 0: every key found; 2: some not found.
    match status.code() {
        Some(0) | Some(2) => Ok(text),
        other => Err(failed(format!("it ended with {other:?}"))),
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
        let plant = |pid: u32| {
            std::fs::create_dir_all(dir.path().join(pid.to_string())).unwrap();
            std::fs::write(
                dir.path().join(pid.to_string()).join("status"),
                "Name:\tx\nUid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\n",
            )
            .unwrap();
        };
        let error = Processes::read(dir.path(), Some(77)).unwrap_err();
        assert!(
            error.contains("process 1") && error.contains("hidepid"),
            "{error}"
        );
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
}
