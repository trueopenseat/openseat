//! The Hub as the first process of its container (stage 6, piece 6.1-H;
//! the chart's `hub.firstProcess: hub`, its default).
//!
//! On a node whose default AppArmor profile refuses a signal between two
//! processes of one container, a first process such as `tini` cannot
//! pass the kubelet's `TERM` on to the Hub: the Hub is killed, leaves no
//! mark of a clean stop, and the sweep of pods without a row stays shut
//! after every restart (C35, C69 (1)). So the chart runs the Hub as the
//! first process. The kernel gives such a process no default action for
//! a signal; the Hub sets its own for `TERM` and `INT`
//! ([`crate::shutdown::requested`]). And every process of the container
//! whose parent ends becomes its child: the Hub reaps those here.
//!
//! The Hub's own children are waited for where they are started. A
//! zombie is reaped here only when it was a zombie at the round before
//! too, a round apart, so that no status is taken from a wait that is
//! about to read it: what is left is an orphan nobody waits for.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How often the zombies are looked for.
pub const EVERY: Duration = Duration::from_secs(30);

/// A process: its id and its start time (in clock ticks after boot), so
/// that an id used again is another process.
type Proc = (u32, u64);

/// The zombies whose parent is `parent`, from a `/proc` at `proc_root`.
pub fn zombie_children(proc_root: &Path, parent: u32) -> Vec<Proc> {
    let Ok(entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        if let Some((state, ppid, start)) = parse_stat(&stat)
            && state == 'Z'
            && ppid == parent
        {
            found.push((pid, start));
        }
    }
    found
}

/// The state, the parent and the start time of a `stat` line. The
/// command's name, in parentheses, may hold spaces and parentheses: the
/// fields are read after the last `)`.
fn parse_stat(stat: &str) -> Option<(char, u32, u64)> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // Field 3 is the state, 4 the parent, 22 the start time; `rest`
    // begins at field 3.
    let state = fields.first()?.chars().next()?;
    let ppid = fields.get(1)?.parse().ok()?;
    let start = fields.get(19)?.parse().ok()?;
    Some((state, ppid, start))
}

/// The zombies of one parent, reaped a round after they were first seen.
pub struct Reaper {
    proc_root: PathBuf,
    parent: u32,
    seen: HashSet<Proc>,
}

impl Reaper {
    pub fn new(proc_root: impl Into<PathBuf>, parent: u32) -> Reaper {
        Reaper {
            proc_root: proc_root.into(),
            parent,
            seen: HashSet::new(),
        }
    }

    /// One round: the ids of the zombies reaped, those that were zombies
    /// at the round before too.
    pub fn round(&mut self) -> Vec<u32> {
        let now: HashSet<Proc> = zombie_children(&self.proc_root, self.parent)
            .into_iter()
            .collect();
        let mut reaped = Vec::new();
        for process in &now {
            if !self.seen.contains(process) {
                continue;
            }
            let Some(pid) = i32::try_from(process.0)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
            else {
                continue;
            };
            if let Ok(Some(_)) =
                rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::NOHANG)
            {
                reaped.push(process.0);
            }
        }
        self.seen = now
            .into_iter()
            .filter(|(pid, _)| !reaped.contains(pid))
            .collect();
        reaped
    }
}

/// Starts the reaping when this process is the first of its container.
pub fn start_if_first_process() {
    if std::process::id() != 1 {
        return;
    }
    tokio::spawn(async {
        let mut reaper = Reaper::new("/proc", 1);
        loop {
            tokio::time::sleep(EVERY).await;
            let reaped = reaper.round();
            if !reaped.is_empty() {
                tracing::debug!(?reaped, "orphaned processes reaped");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHILD: &str = "OPENSEAT_TEST_REAPER_CHILD";

    #[test]
    fn the_fields_of_stat_are_read_after_the_name() {
        let stat = "4242 (a (b) c) Z 1 4242 4242 0 -1 4194564 0 0 0 0 0 0 0 0 20 0 1 0 98765 0 0";
        assert_eq!(parse_stat(stat), Some(('Z', 1, 98765)));
        assert_eq!(parse_stat("4242 (x) S"), None);
    }

    /// An orphan is reaped by whoever it was given to, a round after it
    /// was first seen as a zombie. The test runs in a process of its own
    /// that takes orphans as the first process of a container does (a
    /// "subreaper"), so that no other test's child is near it.
    #[test]
    fn an_orphan_given_to_the_hub_is_reaped_a_round_after_it_is_seen() {
        if std::env::var_os(CHILD).is_some() {
            return as_the_first_process();
        }
        let ran = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "reaper::tests::an_orphan_given_to_the_hub_is_reaped_a_round_after_it_is_seen",
                "--exact",
                "--test-threads=1",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            ran.status.success(),
            "{}{}",
            String::from_utf8_lossy(&ran.stdout),
            String::from_utf8_lossy(&ran.stderr)
        );
        assert!(
            String::from_utf8_lossy(&ran.stdout).contains("reaped as it should be"),
            "{}",
            String::from_utf8_lossy(&ran.stdout)
        );
    }

    fn as_the_first_process() {
        rustix::process::set_child_subreaper(Some(rustix::process::getpid())).unwrap();
        let me = std::process::id();
        // A shell that leaves a child behind and ends: the child is given
        // to this process, and ends as a zombie nobody waits for.
        let shell = std::process::Command::new("sh")
            .args(["-c", "sleep 0.2 & exit 0"])
            .status()
            .unwrap();
        assert!(shell.success());
        std::thread::sleep(Duration::from_millis(800));
        let zombies = zombie_children(Path::new("/proc"), me);
        assert_eq!(zombies.len(), 1, "{zombies:?}");
        let mut reaper = Reaper::new("/proc", me);
        assert!(reaper.round().is_empty(), "not at its first sight");
        assert_eq!(reaper.round(), vec![zombies[0].0]);
        assert!(zombie_children(Path::new("/proc"), me).is_empty());
        println!("reaped as it should be");
    }
}
