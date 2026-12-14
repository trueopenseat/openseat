//! The two directories a content pod splits between its containers
//! (stage 6, §2 "A content pod", C10, C30).
//!
//! *   The **shared directory** is mounted in both containers, memory-backed
//!     and small (16 MiB): the launcher's own binary, which the pod's first
//!     container copied there ([`Layout::launcher`]); the application's
//!     Unix socket ([`Layout::app_socket`]); and the socket between the
//!     launcher and the agent ([`Layout::agent_socket`]), which the agent
//!     listens on, mode 0600.
//! *   The **agent's directory** is mounted in the agent's container only:
//!     the instance's log and its generations ([`Layout::log`]) and the
//!     mark `deadline` ([`Layout::deadline_mark`]). What keeps the
//!     application from it is that its container does not mount it: not a
//!     mode, not an owner, since both containers run as one user id. So
//!     nothing under it is ever opened by the launcher (which is given the
//!     shared directory's paths only), and the Hub's probe asks the
//!     application's container to open each of [`Layout::agent_only`] and
//!     expects every one to fail ([`Layout::reachable_from`]).
//!
//! The paths are the pod builder's to choose (piece 6.1-C): these are the
//! defaults, and a [`Layout`] built from other roots names the same files.

use std::path::{Component, Path, PathBuf};

/// The shared directory's usual place in both containers.
pub const SHARED_DIR: &str = "/openseat/shared";
/// The agent's own directory's usual place, in the agent's container only.
pub const AGENT_DIR: &str = "/openseat/agent";
/// The launcher's binary, in the shared directory.
pub const LAUNCHER_NAME: &str = "launcher";
/// The socket the agent listens on for the launcher, in the shared directory.
pub const AGENT_SOCKET_NAME: &str = "agent.sock";
/// The application's Unix socket, in the shared directory.
pub const APP_SOCKET_NAME: &str = "app.sock";
/// The instance's log, in the agent's directory.
pub const LOG_NAME: &str = "log";

/// Where the pod's two directories are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    shared: PathBuf,
    agent: PathBuf,
}

/// Why a layout is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Overlap(pub String);

impl std::fmt::Display for Overlap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Overlap {}

impl Default for Layout {
    fn default() -> Self {
        Layout {
            shared: PathBuf::from(SHARED_DIR),
            agent: PathBuf::from(AGENT_DIR),
        }
    }
}

/// `path` as its normal components, or `None` when it is not absolute or
/// holds `..` (which could name the other directory by another route).
fn normal(path: &Path) -> Option<Vec<&std::ffi::OsStr>> {
    if !path.is_absolute() {
        return None;
    }
    path.components()
        .map(|c| match c {
            Component::RootDir | Component::CurDir => Some(None),
            Component::Normal(name) => Some(Some(name)),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .map(|parts| parts.into_iter().flatten().collect())
}

impl Layout {
    /// A layout of two absolute paths that hold neither the other nor the
    /// same place: a directory under the shared one would be mounted in
    /// both containers.
    pub fn new(shared: impl Into<PathBuf>, agent: impl Into<PathBuf>) -> Result<Layout, Overlap> {
        let (shared, agent) = (shared.into(), agent.into());
        let (Some(s), Some(a)) = (normal(&shared), normal(&agent)) else {
            return Err(Overlap(
                "the two directories are absolute paths with no `..`".to_owned(),
            ));
        };
        if s.is_empty() || a.is_empty() {
            return Err(Overlap("neither directory is the root".to_owned()));
        }
        if s.starts_with(&a) || a.starts_with(&s) {
            return Err(Overlap(format!(
                "the agent's directory {} and the shared directory {} are one place or one is \
                 inside the other: what is under the shared directory is mounted in both \
                 containers",
                agent.display(),
                shared.display()
            )));
        }
        Ok(Layout { shared, agent })
    }

    pub fn shared(&self) -> &Path {
        &self.shared
    }

    pub fn agent(&self) -> &Path {
        &self.agent
    }

    /// The launcher's binary.
    pub fn launcher(&self) -> PathBuf {
        self.shared.join(LAUNCHER_NAME)
    }

    /// The socket the agent listens on for the launcher.
    pub fn agent_socket(&self) -> PathBuf {
        self.shared.join(AGENT_SOCKET_NAME)
    }

    /// The application's Unix socket.
    pub fn app_socket(&self) -> PathBuf {
        self.shared.join(APP_SOCKET_NAME)
    }

    /// The instance's log, in the agent's directory.
    pub fn log(&self) -> PathBuf {
        self.agent.join(LOG_NAME)
    }

    /// The mark `deadline`, in the agent's directory.
    pub fn deadline_mark(&self) -> PathBuf {
        self.agent.join(crate::deadline::MARK_NAME)
    }

    /// Every path that only the agent's container may see: the agent's
    /// directory, the log and its generations, and the mark.
    pub fn agent_only(&self) -> Vec<PathBuf> {
        let mut paths = vec![self.agent.clone(), self.log(), self.deadline_mark()];
        for n in 1..=crate::outlog::GENERATIONS {
            paths.push(self.agent.join(format!("{LOG_NAME}.{n}")));
        }
        paths
    }

    /// Every path both containers see.
    pub fn both(&self) -> Vec<PathBuf> {
        vec![
            self.shared.clone(),
            self.launcher(),
            self.agent_socket(),
            self.app_socket(),
        ]
    }

    /// The agent-only paths that a process of the application's container
    /// can look at, seen from where the check runs: a path that `stat`
    /// finds (a link is not followed, so a link counts) is reachable. It
    /// is empty where the application's container does not mount the
    /// agent's directory, which is the split; the Hub's probe runs the
    /// check there (U-E3).
    pub fn reachable_from(&self) -> Vec<PathBuf> {
        self.agent_only()
            .into_iter()
            .filter(|path| std::fs::symlink_metadata(path).is_ok())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_directories_are_apart() {
        let layout = Layout::default();
        assert_eq!(Layout::new(SHARED_DIR, AGENT_DIR).unwrap(), layout);
        for only in layout.agent_only() {
            assert!(
                !only.starts_with(layout.shared()),
                "{} is under the shared directory",
                only.display()
            );
        }
        for both in layout.both() {
            assert!(
                !both.starts_with(layout.agent()),
                "{} is under the agent's directory",
                both.display()
            );
        }
        assert_eq!(
            layout.agent_socket(),
            Path::new("/openseat/shared/agent.sock")
        );
        assert_eq!(layout.log(), Path::new("/openseat/agent/log"));
        assert_eq!(
            layout.deadline_mark(),
            Path::new("/openseat/agent/deadline")
        );
    }

    #[test]
    fn one_inside_the_other_or_the_same_is_refused() {
        assert!(Layout::new("/a/shared", "/a/shared/agent").is_err());
        assert!(Layout::new("/a/agent/shared", "/a/agent").is_err());
        assert!(Layout::new("/a/x", "/a/x").is_err());
        assert!(Layout::new("/a/x/", "/a/x/./").is_err());
        assert!(Layout::new("/", "/a").is_err());
        assert!(Layout::new("relative", "/a").is_err());
        assert!(Layout::new("/a/shared", "/a/shared/../agent").is_err());
        // A name that only starts like the other is not inside it.
        assert!(Layout::new("/a/shared", "/a/shared2").is_ok());
    }

    #[test]
    fn the_check_sees_what_a_container_that_mounts_the_directory_would() {
        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().join("shared");
        let agent = tmp.path().join("agent");
        std::fs::create_dir(&shared).unwrap();
        let layout = Layout::new(&shared, &agent).unwrap();
        // The directory is not there (not mounted): nothing is reachable.
        assert!(layout.reachable_from().is_empty());
        // Mounted: the directory and what is in it are.
        std::fs::create_dir(&agent).unwrap();
        std::fs::write(layout.log(), b"x").unwrap();
        let reachable = layout.reachable_from();
        assert!(reachable.contains(&agent));
        assert!(reachable.contains(&layout.log()));
        assert!(!reachable.contains(&layout.deadline_mark()));
    }
}
