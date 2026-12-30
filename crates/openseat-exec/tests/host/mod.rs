//! What the host tests share: deciding whether this machine can run them,
//! and making a `SystemdBackend` over the real helper.
//!
//! A host test needs systemd as the service manager, a running
//! `openseat-helper`, and the helper's configuration file. Without them a
//! host test FAILS. It does not skip itself, because a security test that
//! is silently skipped looks like one that passed. Only where
//! `OPENSEAT_SKIP_HOST_TESTS=1` is set, as in the ordinary CI job, does it
//! report that it was skipped and pass.
//!
//! The tests run as the Hub's user, because the helper serves nobody
//! else. `scripts/host-tests.sh` arranges all of it.
//!
//! *   `OPENSEAT_HOST_CONFIG`: the configuration file the helper was
//!     started with; required, there is no default, so that a test never
//!     reaches an installation's file. It must set `isolation.namespace`
//!     (C156): the helper socket and the runtime directory are those of
//!     that prefix, and a configuration without one is refused. Its data
//!     directory is used.

#![allow(dead_code)]

use openseat_exec::env::BuildSettings;
use openseat_exec::systemd::SystemdBackend;
use openseat_exec::systemd::helper_client::HelperClient;
use openseat_exec::systemd::volumes::VolumeSettings;
use openseat_types::config::HubConfig;
use openseat_types::paths::{Layout, Prefix};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const SKIP_VARIABLE: &str = "OPENSEAT_SKIP_HOST_TESTS";
pub const CONFIG_VARIABLE: &str = "OPENSEAT_HOST_CONFIG";

/// The configuration the tests use. There is no default: a fallback to an
/// installation's file would aim the tests at its names.
pub fn config_path() -> PathBuf {
    std::env::var_os(CONFIG_VARIABLE)
        .map(PathBuf::from)
        .unwrap_or_else(|| panic!("set {CONFIG_VARIABLE} to the test configuration"))
}

/// The prefix of the configuration's namespace. A configuration without
/// one is refused: the tests never run in the default namespace.
pub fn prefix_of(config: &HubConfig) -> Prefix {
    assert!(
        config.isolation.namespace.is_some(),
        "the host tests refuse a configuration without `isolation.namespace`: they must \
         never use the default prefix's names"
    );
    config.isolation.prefix()
}

/// Why this machine cannot run the host tests, or `None` when it can.
pub fn missing() -> Option<String> {
    // The directory systemd creates when it is the service manager.
    if !Path::new("/run/systemd/system").is_dir() {
        return Some("systemd is not this machine's service manager".to_owned());
    }
    let Some(path) = std::env::var_os(CONFIG_VARIABLE).map(PathBuf::from) else {
        return Some(format!("{CONFIG_VARIABLE} names no test configuration"));
    };
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Some(format!("cannot read the configuration {}", path.display()));
    };
    let config =
        HubConfig::parse(&text).unwrap_or_else(|e| panic!("{}: {}", path.display(), e.message));
    let socket = prefix_of(&config).helper_socket();
    if !socket.exists() {
        return Some(format!(
            "openseat-helper is not listening on {}",
            socket.display()
        ));
    }
    None
}

/// Decides between running, skipping and failing. Returns whether to run.
pub fn host_tests_can_run(missing: Option<String>, skip: Option<&str>) -> Result<bool, String> {
    match (missing, skip) {
        (None, _) => Ok(true),
        (Some(why), Some("1")) => {
            eprintln!("SKIPPED: a host test did not run: {why}");
            Ok(false)
        }
        (Some(why), _) => Err(format!(
            "the host tests cannot run here: {why}. Run them on a host with systemd and the \
             helper (`scripts/host-tests.sh`). Set {SKIP_VARIABLE}=1 only where a skipped \
             security test is acceptable and visible, as in the ordinary CI job"
        )),
    }
}

/// Whether to run. Panics on a machine that cannot, unless the skip was
/// asked for by name.
pub fn should_run() -> bool {
    let skip = std::env::var(SKIP_VARIABLE).ok();
    match host_tests_can_run(missing(), skip.as_deref()) {
        Ok(run) => run,
        Err(why) => panic!("{why}"),
    }
}

/// The host as the helper's configuration describes it.
pub struct Host {
    pub config: HubConfig,
    pub layout: Layout,
    pub python: PathBuf,
}

impl Host {
    /// Reads the helper's configuration. Panics with what to do when the
    /// test was started the wrong way.
    pub fn read() -> Host {
        let path = config_path();
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!(
                "cannot read the helper's configuration {}: {e}. Set {CONFIG_VARIABLE} to the \
                 file the helper was started with",
                path.display()
            )
        });
        let config =
            HubConfig::parse(&text).unwrap_or_else(|e| panic!("{}: {}", path.display(), e.message));
        let prefix = prefix_of(&config);
        let layout = Layout::for_prefix(&config.server.data_dir, &prefix);
        let owner = std::fs::metadata(layout.data_dir())
            .unwrap_or_else(|e| panic!("the data directory cannot be read: {e}"))
            .uid();
        let me = rustix::process::getuid().as_raw();
        assert_eq!(
            me, owner,
            "host tests run as the Hub's user, the owner of the data directory (user id \
             {owner}); this process has user id {me}. Use `scripts/host-tests.sh`"
        );
        let python = config
            .interpreters
            .python
            .first()
            .expect("the configuration lists a Python interpreter")
            .path
            .clone();
        Host {
            config,
            layout,
            python,
        }
    }

    pub fn build_settings(&self) -> BuildSettings {
        BuildSettings {
            uv: self.config.tools.uv.clone(),
            allowed_hosts: self.config.repositories.allowed_hosts.clone(),
            python: self
                .config
                .interpreters
                .python
                .iter()
                .map(|i| openseat_exec::backend::Interpreter {
                    version: i.version.clone(),
                    path: i.path.clone(),
                })
                .collect(),
            timeout: self.config.builds.timeout.as_std(),
            ..BuildSettings::default()
        }
    }

    pub fn backend(&self) -> SystemdBackend {
        SystemdBackend::new(
            self.layout.clone(),
            HelperClient::for_prefix(self.layout.prefix()),
            self.build_settings(),
        )
        .with_volume_settings(VolumeSettings {
            volume_gids: self.config.isolation.volume_gids.is_some(),
            project_ids: self.config.storage.project_ids.is_some(),
        })
    }

    /// An empty, finished environment directory: enough for a program
    /// that needs no packages.
    pub fn empty_environment(&self) -> PathBuf {
        let path = self.layout.environment(&"0".repeat(64));
        std::fs::create_dir_all(&path).expect("the environments directory is the Hub's");
        path
    }
}

/// The control-group controllers resource limits need and this host's
/// systemd does not have. Empty on a normally booted host.
///
/// Limits are set as properties of each unit; the kernel enforces them
/// only where the controller is enabled in the unit's part of the tree.
/// Read at the top of systemd's tree, which says what a unit can be given:
/// systemd turns `cpu` on in a slice only while a unit there has a limit for
/// it, so the slice's own list lacks it before the first such unit.
pub fn missing_controllers() -> Vec<&'static str> {
    let enabled = std::fs::read_to_string("/sys/fs/cgroup/cgroup.controllers").unwrap_or_default();
    ["memory", "pids", "cpu"]
        .into_iter()
        .filter(|needed| !enabled.split_whitespace().any(|have| have == *needed))
        .collect()
}
