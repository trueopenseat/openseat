//! The harness of stage 5.2 (piece 5.2-H): a node in a process-id
//! namespace of its own (C93, C107).
//!
//! The node's Hub is process 1 of a new process-id namespace, with a
//! mount namespace of its own in which `/proc` shows that namespace
//! alone. So the Hub sees no process of the test or of another node, and
//! the number it has for itself is not the number the test finds it
//! under. In the same mount namespace the node's runtime directory is
//! put over the place where the Hub keeps its runtime files, so that the
//! node has a runtime directory of its own, or another node's, as the
//! test asks.
//!
//! Making the namespaces needs root. The Hub itself runs as an
//! unprivileged user, with a small environment of its own: nothing of
//! root's environment reaches it.
//!
//! The Hub is the first process of its namespace. So when it ends, by a
//! clean stop as by a kill, everything in the namespace ends with it.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Whether this process is root.
pub fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

/// The unprivileged user that the Hubs and the database server run as
/// when the test itself is root.
#[derive(Clone, Debug)]
pub struct RunAs {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    /// The user's home directory, as the system has it.
    pub home: String,
}

/// The environment of a program that root starts as another user: the
/// `PATH` of the test and the user's own home. Nothing else of root's
/// environment, which may hold what the user must not read.
fn small_environment(command: &mut Command, home: &str) {
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    command.env("HOME", home);
    super::outside_a_cluster(command);
}

impl RunAs {
    /// The user `name`, with the numbers the system has for it.
    pub fn named(name: &str) -> Result<RunAs, String> {
        let number = |flag: &str| {
            let output = Command::new("id")
                .args([flag, name])
                .output()
                .map_err(|e| format!("`id` does not run: {e}"))?;
            String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse::<u32>()
                .map_err(|_| format!("the system knows no user `{name}`"))
        };
        let entry = Command::new("getent")
            .args(["passwd", name])
            .output()
            .map_err(|e| format!("`getent` does not run: {e}"))?;
        let home = String::from_utf8_lossy(&entry.stdout)
            .trim()
            .split(':')
            .nth(5)
            .filter(|home| !home.is_empty())
            .unwrap_or("/")
            .to_owned();
        let run_as = RunAs {
            name: name.to_owned(),
            uid: number("-u")?,
            gid: number("-g")?,
            home,
        };
        if run_as.uid == 0 {
            return Err(format!("the user `{name}` is root"));
        }
        Ok(run_as)
    }

    /// `program`, run as this user with the user's groups and a small
    /// environment. With `own_session` the program leads a session of its
    /// own.
    pub fn command_in(&self, program: &Path, own_session: bool) -> Command {
        let mut command = if own_session {
            let mut command = Command::new("setsid");
            command.arg("setpriv");
            command
        } else {
            Command::new("setpriv")
        };
        small_environment(&mut command, &self.home);
        command
            .arg("--reuid")
            .arg(self.uid.to_string())
            .arg("--regid")
            .arg(self.gid.to_string())
            .args(["--init-groups", "--"])
            .arg(program);
        command
    }

    /// `program`, run as this user with the user's groups and a small
    /// environment.
    pub fn command(&self, program: &Path) -> Command {
        self.command_in(program, false)
    }

    /// Gives `path`, with everything in it, to this user.
    pub fn own(&self, path: &Path) {
        let status = Command::new("chown")
            .arg("-R")
            .arg(format!("{}:{}", self.uid, self.gid))
            .arg(path)
            .status()
            .expect("chown runs");
        assert!(
            status.success(),
            "{} is given to {}",
            path.display(),
            self.name
        );
    }
}

/// Why a node cannot have a namespace of its own here, if it cannot.
pub fn unavailable() -> Option<String> {
    if !is_root() {
        return Some(
            "a node in a process-id namespace of its own needs root: only the tests of the \
             `host` job, which run as root, may ask for it"
                .to_owned(),
        );
    }
    for program in ["unshare", "setpriv", "mount", "setsid"] {
        let found = std::env::var_os("PATH")
            .into_iter()
            .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
            .any(|dir| dir.join(program).is_file());
        if !found {
            return Some(format!(
                "a node in a process-id namespace of its own needs the program `{program}` \
                 on the PATH"
            ));
        }
    }
    None
}

/// The command that starts `hub serve --config config` as `user`, as
/// process 1 of new process-id and mount namespaces and as the leader of
/// a session of its own. With `over`, the directory `over.0` is put over
/// `over.1` first, for the node alone.
pub fn command(hub: &Path, config: &Path, user: &RunAs, over: Option<(&Path, &Path)>) -> Command {
    let mut command = Command::new("unshare");
    small_environment(&mut command, &user.home);
    command.args([
        "--pid",
        "--fork",
        "--kill-child",
        "--mount",
        "--mount-proc",
        "--",
        "setsid",
        "sh",
        "-c",
    ]);
    // The shell is process 1 until it becomes the Hub.
    let mount = if over.is_some() {
        "mount --bind \"$1\" \"$2\" && "
    } else {
        ""
    };
    command.arg(format!(
        "{mount}exec setpriv --reuid \"$3\" --regid \"$4\" --init-groups -- \"$5\" serve --config \"$6\""
    ));
    command.arg("sh");
    let (from, to) = over.unwrap_or((Path::new(""), Path::new("")));
    command
        .arg(from)
        .arg(to)
        .arg(user.uid.to_string())
        .arg(user.gid.to_string())
        .arg(hub)
        .arg(config);
    command
}

/// The number, as the test sees it, of the Hub that the `unshare`
/// process `outer` started: its child, once that child runs the program
/// `hub`. `None` when `outer` has ended first: a Hub that was refused may
/// be gone before anybody saw it. Fails the test after `limit`.
pub fn hub_under(outer: &std::process::Child, hub: &Path, limit: Duration) -> Option<u32> {
    let hub = std::fs::canonicalize(hub).unwrap_or_else(|_| hub.to_owned());
    let deadline = Instant::now() + limit;
    let number = outer.id();
    loop {
        let children = std::fs::read_to_string(format!("/proc/{number}/task/{number}/children"))
            .unwrap_or_default();
        for child in children.split_whitespace() {
            let exe = std::fs::read_link(format!("/proc/{child}/exe")).unwrap_or_default();
            if exe == hub {
                return Some(child.parse().expect("a process number"));
            }
        }
        // Not collected here: the caller asks for the status later.
        if std::fs::read_to_string(format!("/proc/{number}/stat"))
            .ok()
            .and_then(|stat| {
                stat[stat.rfind(')')? + 1..]
                    .split_whitespace()
                    .next()
                    .map(|state| state == "Z")
            })
            .unwrap_or(true)
        {
            return None;
        }
        assert!(
            Instant::now() < deadline,
            "the Hub did not start in its namespace within {} s",
            limit.as_secs()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The number the process has for itself in its own namespace: the last
/// number of `NSpid`, where the test knows it as `pid`.
pub fn number_inside(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:"))?
        .split_whitespace()
        .last()?
        .parse()
        .ok()
}

/// The `/proc` that the process `pid` sees, read from outside.
fn proc_of(pid: u32) -> PathBuf {
    PathBuf::from(format!("/proc/{pid}/root/proc"))
}

/// The processes that the process `pid` sees: each with the number it
/// has there and its command line.
pub fn seen_by(pid: u32) -> Vec<(u32, String)> {
    let mut seen = Vec::new();
    for entry in std::fs::read_dir(proc_of(pid))
        .into_iter()
        .flatten()
        .flatten()
    {
        let Ok(number) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let line = std::fs::read(entry.path().join("cmdline")).unwrap_or_default();
        let line = String::from_utf8_lossy(&line).replace('\0', " ");
        seen.push((number, line.trim().to_owned()));
    }
    seen.sort();
    seen
}
