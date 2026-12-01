//! The network of instances with `network = allow`: one network namespace
//! and one `pasta` process for each, held by a unit of its own (see
//! `unit::network`).
//!
//! The helper starts that unit before the instance's and stops it after
//! it. An instance's unit is bound to it, so an instance never runs
//! without its namespace. Network units are systemd's, like instances:
//! they outlive the helper and the Hub. One whose instance is gone is
//! stopped when the helper starts and whenever an instance is stopped.
//!
//! A network unit removes its namespace when it stops. The helper does
//! not rely on that alone: where the namespace is still there after its
//! unit is gone, a unit of its own removes it (`unit::network_removal`
//! says when that happens; found on systemd 257 of Debian 13).

use crate::log::{Event, Record};
use crate::request::{Done, Helper, Refusal};
use crate::unit::{self, Handles, NETWORK_DESCRIPTION, PASTA_PACKAGE};
use openseat_types::helper_protocol::UnitState;
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::{Duration, Instant};

/// Why instances with network access cannot run on this host, or `None`
/// when `pasta` is installed.
pub fn pasta_missing(pasta: &Path) -> Option<String> {
    if pasta.is_file() {
        return None;
    }
    Some(format!(
        "`{}` is not installed, so an instance with `network = allow` cannot be given a \
         network of its own; install the package `{PASTA_PACKAGE}` (`apt install \
         {PASTA_PACKAGE}`, or `dnf install {PASTA_PACKAGE}`)",
        pasta.display()
    ))
}

/// Makes the directory of the namespaces and the resolver configuration
/// instances see. The directory must be root's own and writable by nobody
/// else: units join whatever is bound there.
pub fn prepare_dir(dir: &Path) -> Result<(), String> {
    let say = |what: &str, e: std::io::Error| format!("cannot {what} `{}`: {e}", dir.display());
    match std::fs::create_dir(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(say("create", e)),
    }
    let meta = std::fs::symlink_metadata(dir).map_err(|e| say("read", e))?;
    if !meta.is_dir() || meta.uid() != 0 {
        return Err(format!(
            "`{}` is not a directory of root; remove it and start the helper again",
            dir.display()
        ));
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| say("set the mode of", e))?;
    // A host without the file has no resolver; instances then have none.
    let host = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    let file = dir.join(unit::RESOLV_CONF_NAME);
    let fresh = dir.join(".resolv.conf.new");
    std::fs::write(&fresh, unit::resolv_conf_text(&host))
        .and_then(|()| std::fs::set_permissions(&fresh, std::fs::Permissions::from_mode(0o644)))
        .and_then(|()| std::fs::rename(&fresh, &file))
        .map_err(|e| format!("cannot write `{}`: {e}", file.display()))
}

impl Helper {
    pub(crate) fn is_running(&self, unit: &str) -> bool {
        self.systemd
            .status(unit)
            .ok()
            .flatten()
            .is_some_and(|r| matches!(r.info.state, UnitState::Activating | UnitState::Active))
    }

    /// Makes the network of `main_unit`, which must be started after it:
    /// a namespace bound at `unit::namespace_path`, connected by `pasta`.
    pub(crate) fn network_up(&self, main_unit: &str) -> Done<()> {
        let host = &self.policy.host;
        if let Some(why) = pasta_missing(&host.pasta) {
            return Err(Refusal::failed(why));
        }
        let network = unit::network(host, main_unit)
            .ok_or_else(|| Refusal::failed(format!("`{main_unit}` cannot have a network unit")))?;
        prepare_dir(&host.netns_dir).map_err(Refusal::failed)?;
        // Left by a unit of this name that ended without being stopped.
        if self.systemd.status(&network.name)?.is_some() {
            self.network_down(main_unit);
        }
        let null = Self::null()?;
        self.systemd
            .start(
                &network,
                Handles {
                    environment: None,
                    log: null.as_fd(),
                    null: null.as_fd(),
                },
            )
            .map_err(|e| {
                Refusal::failed(format!(
                    "the network of `{main_unit}` could not be made: {e}. It needs `{}` \
                     (package `{PASTA_PACKAGE}`) and a default IPv4 route on the host",
                    host.pasta.display()
                ))
            })
    }

    /// Stops the network unit of `main_unit`, if there is one, waits
    /// until it is gone, and makes sure its namespace went with it.
    pub(crate) fn network_down(&self, main_unit: &str) {
        let Some(network) = unit::network_unit(main_unit) else {
            return;
        };
        if matches!(self.systemd.status(&network), Ok(Some(_))) {
            let _ = self.systemd.stop(&network);
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.is_running(&network) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = self.systemd.reset_failed(&network);
        }
        self.remove_left_namespace(main_unit, &network);
    }

    /// Removes the namespace of `main_unit` when its network unit is gone
    /// and the namespace is not: the unit's own commands that remove it
    /// did not run (see `unit::network_removal` for when that happens).
    /// Returns whether there was one to remove.
    fn remove_left_namespace(&self, main_unit: &str, network: &str) -> bool {
        let host = &self.policy.host;
        let Some(path) = unit::namespace_path(host, main_unit) else {
            return false;
        };
        let left = |path: &Path| std::fs::symlink_metadata(path).is_ok();
        // A unit of that name that systemd still knows holds the
        // namespace, or could not be stopped: not ours to pull away.
        if !left(&path) || !matches!(self.systemd.status(network), Ok(None)) {
            return false;
        }
        let started = unit::network_removal(host, main_unit)
            .ok_or_else(|| "it has no unit name".to_owned())
            .and_then(|removal| {
                let null = Self::null().map_err(|e| e.message)?;
                self.systemd
                    .start(
                        &removal,
                        Handles {
                            environment: None,
                            log: null.as_fd(),
                            null: null.as_fd(),
                        },
                    )
                    .map_err(|e| e.to_string())
            });
        if started.is_ok() {
            let deadline = Instant::now() + Duration::from_secs(10);
            while left(&path) && self.is_running(network) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = self.systemd.reset_failed(network);
        }
        let (event, text) = match (&started, left(&path)) {
            (Ok(()), false) => (
                Event::Done,
                format!(
                    "removed the network namespace `{}`, which its unit had left behind",
                    path.display()
                ),
            ),
            (Ok(()), true) => (
                Event::Failed,
                format!(
                    "the network namespace `{}` was left behind by its unit and could not \
                     be removed; `journalctl -u {network}` says why",
                    path.display()
                ),
            ),
            (Err(why), _) => (
                Event::Failed,
                format!(
                    "the network namespace `{}` was left behind by its unit and the unit \
                     that removes it could not be started: {why}",
                    path.display()
                ),
            ),
        };
        self.log.write(&Record {
            subject: Some(network.to_owned()),
            ..Record::new(event, text)
        });
        true
    }

    /// Stops every network unit this helper's configuration made whose
    /// instance systemd no longer knows, and removes every namespace in
    /// this helper's directory that neither an instance nor a network
    /// unit stands for: what a crash, or a stop that failed half-way,
    /// left behind. Returns how many units were stopped and namespaces
    /// removed.
    pub fn sweep_networks(&self) -> usize {
        let Ok(networks) = self.systemd.networks() else {
            return 0;
        };
        let mine = format!(
            "{NETWORK_DESCRIPTION}{}/",
            self.policy.host.netns_dir.display()
        );
        let mut stopped = 0;
        for (network, description) in networks {
            // Another helper's (a second configuration on a test host).
            if !description.starts_with(&mine) {
                continue;
            }
            let Some(main) = unit::main_unit_of(&network) else {
                continue;
            };
            if matches!(self.systemd.status(&main), Ok(None)) {
                self.network_down(&main);
                stopped += 1;
                self.log.write(&Record {
                    subject: Some(network),
                    ..Record::new(
                        Event::Done,
                        format!("stopped a network unit left without its unit `{main}`"),
                    )
                });
            }
        }
        // Namespaces without any unit. The directory is this helper's own.
        let names: Vec<String> = std::fs::read_dir(&self.policy.host.netns_dir)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        for name in names {
            let Some(main) = unit::main_unit_of_namespace(&name) else {
                continue;
            };
            let Some(network) = unit::network_unit(&main) else {
                continue;
            };
            if matches!(self.systemd.status(&main), Ok(None))
                && self.remove_left_namespace(&main, &network)
            {
                stopped += 1;
            }
        }
        stopped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_namespace_directory_must_be_roots_own_and_gets_the_resolver_file() {
        if !rustix::process::getuid().is_root() {
            eprintln!("needs root, as the helper does");
            return;
        }
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("netns");
        prepare_dir(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o755);
        let text = std::fs::read_to_string(dir.join(unit::RESOLV_CONF_NAME)).unwrap();
        assert!(text.contains("nameserver 169.254.1.1\n"), "{text}");
        // Again: nothing changes, nothing fails.
        prepare_dir(&dir).unwrap();

        // A directory someone else owns is refused: a unit would join
        // whatever that user binds there.
        let foreign = parent.path().join("foreign");
        std::fs::create_dir(&foreign).unwrap();
        std::os::unix::fs::chown(&foreign, Some(12345), Some(12345)).unwrap();
        assert!(
            prepare_dir(&foreign)
                .unwrap_err()
                .contains("not a directory of root")
        );
        // So is a link, wherever it points.
        let link = parent.path().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(prepare_dir(&link).is_err());
    }
}

#[cfg(test)]
mod pasta_tests {
    use super::*;

    #[test]
    fn a_host_without_pasta_is_told_which_package_to_install() {
        let why = pasta_missing(Path::new("/nonexistent/pasta")).expect("it is missing");
        assert!(why.contains("install the package `passt`"), "{why}");
        assert!(why.contains("network = allow"), "{why}");
        // A directory of that name is not the program.
        assert!(pasta_missing(Path::new("/usr")).is_some());
        assert_eq!(pasta_missing(Path::new("/proc/self/exe")), None);
    }
}
