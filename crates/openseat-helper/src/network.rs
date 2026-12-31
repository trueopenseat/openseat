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
use crate::unit::{
    self, Handles, NETWORK_DESCRIPTION, PASTA_APPARMOR_FILE, PASTA_APPARMOR_PROFILE, PASTA_PACKAGE,
};
use openseat_types::helper_protocol::UnitState;
use std::os::fd::AsFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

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

/// What the helper can see of AppArmor on its host, for saying why `pasta`
/// was refused its namespace. Read, never changed: loading a profile is
/// the operator's (or the package's) business.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppArmor {
    /// The kernel enforces AppArmor.
    pub enabled: bool,
    /// The package's profile for `pasta` is there to be loaded.
    pub profile_file: bool,
    /// Whether that profile is loaded; `None` when the list of loaded
    /// profiles cannot be read.
    pub profile_loaded: Option<bool>,
}

impl AppArmor {
    pub fn of_host() -> Self {
        let enabled = std::fs::read_to_string("/sys/module/apparmor/parameters/enabled")
            .is_ok_and(|text| text.trim() == "Y");
        Self {
            enabled,
            profile_file: Path::new(PASTA_APPARMOR_FILE).is_file(),
            profile_loaded: std::fs::read_to_string("/sys/kernel/security/apparmor/profiles")
                .ok()
                .map(|text| profile_listed(&text)),
        }
    }
}

/// Whether the package's profile for `pasta` is among the loaded ones, as
/// `/sys/kernel/security/apparmor/profiles` lists them: `name (mode)`.
pub fn profile_listed(profiles: &str) -> bool {
    profiles.lines().any(|line| {
        line.strip_prefix(PASTA_APPARMOR_PROFILE)
            .is_some_and(|rest| rest.starts_with(" ("))
    })
}

/// What `pasta` itself said, among the lines a network unit wrote to the
/// journal: the lines of the commands that make and remove the namespace
/// (`umount` says "not mounted" at every start) are left out. The last
/// three at most.
pub fn pasta_lines(lines: &[String]) -> Vec<String> {
    let said: Vec<String> = lines
        .iter()
        .filter(|line| {
            !["umount: ", "touch: ", "unshare: ", "rm: "]
                .iter()
                .any(|command| line.starts_with(command))
        })
        .cloned()
        .collect();
    let skip = said.len().saturating_sub(3);
    said.into_iter().skip(skip).collect()
}

/// Why the network namespace of `main_unit` could not be made: `how` its
/// unit `network` failed, what `pasta` said, and, where AppArmor refused
/// it, the fix.
pub fn network_failure(
    main_unit: &str,
    network: &str,
    how: &str,
    said: &[String],
    apparmor: &AppArmor,
) -> String {
    let mut text = format!("the network namespace of `{main_unit}` could not be made: {how}");
    if said.is_empty() {
        text.push_str(&format!(
            ". pasta wrote nothing to the journal that the helper could read; \
             `journalctl -u {network}` says why"
        ));
    } else {
        let quoted: Vec<String> = said.iter().map(|line| format!("\"{line}\"")).collect();
        text.push_str(&format!(". pasta said: {}", quoted.join(" ")));
    }
    let refused = said.iter().any(|line| line.contains("Permission denied"));
    if refused && apparmor.enabled {
        let fix = if !apparmor.profile_file {
            format!(
                "the Hub's profile `{PASTA_APPARMOR_FILE}` is missing: install the package \
                 again, or add the line `/run/openseat-netns/{{,*}} r,` to the profile `pasta` \
                 in /etc/apparmor.d/usr.bin.pasta and load it with \
                 `apparmor_parser -r /etc/apparmor.d/usr.bin.pasta`"
            )
        } else if apparmor.profile_loaded == Some(true) {
            format!(
                "the Hub's profile `{PASTA_APPARMOR_PROFILE}` is loaded, but allows only \
                 namespaces under /run/openseat*-netns/; this namespace is elsewhere, or the \
                 profile was changed. Load it again with \
                 `apparmor_parser -r {PASTA_APPARMOR_FILE}`"
            )
        } else {
            let state = if apparmor.profile_loaded == Some(false) {
                "is not loaded"
            } else {
                "may not be loaded"
            };
            format!(
                "the Hub's profile `{PASTA_APPARMOR_PROFILE}` {state}: load it with \
                 `apparmor_parser -r {PASTA_APPARMOR_FILE}`"
            )
        };
        text.push_str(&format!(
            ". AppArmor is enabled on this host and refuses pasta the namespace when pasta \
             runs under the host's own profile for it (as with the passt of Ubuntu 26.04); \
             {fix}, then run `openseat-hub check` again. The kernel log shows the refusal: \
             `journalctl -k -g 'apparmor=.DENIED.'`. See \"pasta cannot open the network \
             namespace\" in docs/troubleshooting.md"
        ));
    } else if refused {
        text.push_str(
            ". Something refused pasta access to its namespace; the kernel log may say what \
             (`journalctl -k`)",
        );
    } else {
        text.push_str(&format!(
            ". It needs `{}` (package `{PASTA_PACKAGE}`) and a default IPv4 route on the host",
            unit::PASTA
        ));
    }
    text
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
    write_resolv_conf(dir, &unit::resolv_conf_text(&host))
}

/// Replaces the resolver configuration in one step, for units that start
/// meanwhile. One at a time: two would share the new file's name, and one
/// would find it gone.
fn write_resolv_conf(dir: &Path, text: &str) -> Result<(), String> {
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let file = dir.join(unit::RESOLV_CONF_NAME);
    let fresh = dir.join(".resolv.conf.new");
    std::fs::write(&fresh, text)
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
        let since = SystemTime::now();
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
                Refusal::failed(self.network_failure_of(
                    main_unit,
                    &network.name,
                    &e.to_string(),
                    since,
                ))
            })
    }

    /// Why the network of `main_unit` could not be made, with what `pasta`
    /// wrote to the journal since `since`; written to the helper's log
    /// too. `how` says how its unit `network` failed.
    pub(crate) fn network_failure_of(
        &self,
        main_unit: &str,
        network: &str,
        how: &str,
        since: SystemTime,
    ) -> String {
        // The journal may hold the last line a moment after systemd saw
        // the unit fail.
        let deadline = Instant::now() + Duration::from_secs(1);
        let said = loop {
            // A second early: the journal is asked by whole seconds.
            let from = since.checked_sub(Duration::from_secs(1)).unwrap_or(since);
            let said = pasta_lines(&self.systemd.journal(network, from));
            if !said.is_empty() || Instant::now() >= deadline {
                break said;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let text = network_failure(main_unit, network, how, &said, &AppArmor::of_host());
        self.log.write(&Record {
            subject: Some(network.to_owned()),
            ..Record::new(Event::Failed, text.clone())
        });
        text
    }

    /// Why the network of `main_unit` is gone, when its unit was started
    /// (at `since`) and has ended or failed since: a `pasta` that went to
    /// the background and then could not open the namespace. `None` while
    /// it runs, and for a unit without a network.
    pub(crate) fn network_ended(&self, main_unit: &str, since: SystemTime) -> Option<String> {
        let network = unit::network_unit(&self.policy.host.prefix, main_unit)?;
        let record = self.systemd.status(&network).ok()??;
        if !matches!(record.info.state, UnitState::Failed | UnitState::Exited) {
            return None;
        }
        let how = match (record.info.exit_code, record.info.signal) {
            (Some(code), _) => format!("its unit `{network}` ended with status {code}"),
            (_, Some(signal)) => format!("its unit `{network}` was ended by signal {signal}"),
            _ => format!("its unit `{network}` ended"),
        };
        Some(self.network_failure_of(main_unit, &network, &how, since))
    }

    /// Stops the network unit of `main_unit`, if there is one, waits
    /// until it is gone, and makes sure its namespace went with it.
    pub(crate) fn network_down(&self, main_unit: &str) {
        let Some(network) = unit::network_unit(&self.policy.host.prefix, main_unit) else {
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
            let Some(main) = unit::main_unit_of(&self.policy.host.prefix, &network) else {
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
            let Some(main) = unit::main_unit_of_namespace(&self.policy.host.prefix, &name) else {
                continue;
            };
            let Some(network) = unit::network_unit(&self.policy.host.prefix, &main) else {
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

    const MAIN: &str = "openseat-p-0123456789ab-first.service";
    const NETWORK: &str = "openseat-n-p-0123456789ab-first.service";

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|l| (*l).to_owned()).collect()
    }

    /// What was seen on Ubuntu 26.04, in the journal of the network unit.
    fn refused() -> Vec<String> {
        pasta_lines(&lines(&[
            "umount: /run/openseat-netns/p-0123456789ab-first: not mounted.",
            "Couldn't open network namespace /run/openseat-netns/p-0123456789ab-first: \
             Permission denied",
        ]))
    }

    #[test]
    fn only_pastas_own_lines_are_quoted() {
        assert_eq!(
            refused(),
            [
                "Couldn't open network namespace /run/openseat-netns/p-0123456789ab-first: \
              Permission denied"
            ]
        );
        let many = lines(&["a", "rm: x", "b", "c", "d"]);
        assert_eq!(pasta_lines(&many), ["b", "c", "d"]);
    }

    #[test]
    fn a_namespace_apparmor_refused_is_named_with_pastas_line_and_the_fix() {
        let apparmor = AppArmor {
            enabled: true,
            profile_file: true,
            profile_loaded: Some(false),
        };
        let text = network_failure(
            MAIN,
            NETWORK,
            "it ended with status 1",
            &refused(),
            &apparmor,
        );
        assert!(
            text.starts_with(&format!(
                "the network namespace of `{MAIN}` could not be made: it ended with status 1. \
                 pasta said: \"Couldn't open network namespace /run/openseat-netns/"
            )),
            "{text}"
        );
        for wanted in [
            "AppArmor is enabled",
            "`openseat-pasta` is not loaded",
            "`apparmor_parser -r /etc/apparmor.d/openseat-pasta`",
            "openseat-hub check",
            "journalctl -k",
            "docs/troubleshooting.md",
        ] {
            assert!(text.contains(wanted), "`{wanted}` is missing: {text}");
        }
        // Without the package's profile: the line to add by hand.
        let missing = AppArmor {
            profile_file: false,
            ..apparmor.clone()
        };
        let text = network_failure(MAIN, NETWORK, "x", &refused(), &missing);
        assert!(text.contains("/run/openseat-netns/{,*} r,"), "{text}");
        assert!(text.contains("/etc/apparmor.d/usr.bin.pasta"), "{text}");
        // Loaded, and still refused: the profile does not cover the path.
        let loaded = AppArmor {
            profile_loaded: Some(true),
            ..apparmor
        };
        let text = network_failure(MAIN, NETWORK, "x", &refused(), &loaded);
        assert!(text.contains("is loaded, but allows only"), "{text}");
    }

    #[test]
    fn without_apparmor_no_apparmor_fix_is_given() {
        let none = AppArmor {
            enabled: false,
            profile_file: false,
            profile_loaded: None,
        };
        let text = network_failure(MAIN, NETWORK, "x", &refused(), &none);
        assert!(text.contains("pasta said: "), "{text}");
        assert!(!text.contains("apparmor_parser"), "{text}");
        // Another failure: what pasta needs.
        let other = lines(&["No routable interface for IPv4: IPv4 is disabled"]);
        let text = network_failure(MAIN, NETWORK, "x", &other, &none);
        assert!(text.contains("No routable interface"), "{text}");
        assert!(text.contains("default IPv4 route"), "{text}");
        // Nothing in the journal: where to look.
        let text = network_failure(MAIN, NETWORK, "x", &[], &none);
        assert!(
            text.contains(&format!("`journalctl -u {NETWORK}`")),
            "{text}"
        );
    }

    #[test]
    fn the_loaded_profiles_are_read_from_apparmors_list() {
        assert!(profile_listed(
            "pasta (enforce)\nopenseat-pasta (enforce)\n/usr/bin/man (enforce)\n"
        ));
        assert!(profile_listed("openseat-pasta (complain)\n"));
        assert!(!profile_listed(
            "pasta (enforce)\nopenseat-pasta-old (enforce)\n"
        ));
        assert!(!profile_listed(""));
    }

    #[test]
    fn a_host_without_pasta_is_told_which_package_to_install() {
        let why = pasta_missing(Path::new("/nonexistent/pasta")).expect("it is missing");
        assert!(why.contains("install the package `passt`"), "{why}");
        assert!(why.contains("network = allow"), "{why}");
        // A directory of that name is not the program.
        assert!(pasta_missing(Path::new("/usr")).is_some());
        assert_eq!(pasta_missing(Path::new("/proc/self/exe")), None);
    }

    #[test]
    fn units_that_start_at_the_same_time_all_write_the_resolver_file() {
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..200 {
                        write_resolv_conf(dir.path(), "nameserver 192.0.2.1\n").unwrap();
                    }
                });
            }
        });
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [unit::RESOLV_CONF_NAME]);
    }
}
