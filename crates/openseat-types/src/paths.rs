//! Where things are on the host. One definition, used by the Hub and the
//! helper, so that the two cannot disagree.

use crate::id::{BuildId, BundleId, InstanceId, SpaceId};
use std::path::{Path, PathBuf};

/// The data-directory layout version this release writes and accepts.
pub const LAYOUT_VERSION: u32 = 1;

pub const DEFAULT_CONFIG_FILE: &str = "/etc/openseat/hub.toml";
pub const DEFAULT_DATA_DIR: &str = "/var/lib/openseat";
pub const DEFAULT_KEYS_DIR: &str = "/etc/openseat/keys";
pub const DEFAULT_RUN_DIR: &str = "/run/openseat";

/// The name of an instance's socket inside its runtime directory. One
/// character, to keep socket paths short.
pub const SOCKET_NAME: &str = "s";

/// The name of a build proxy's socket inside the build's runtime directory.
pub const BUILD_PROXY_SOCKET_NAME: &str = "p";

/// The port a build's programs find their proxy on, on the loopback
/// address of the build unit's own, otherwise empty, network namespace
/// (systemd backend). Nothing outside the unit can reach it.
pub const BUILD_RELAY_PORT: u16 = 3128;

/// The directories of one Hub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    data_dir: PathBuf,
    run_dir: PathBuf,
}

impl Default for Layout {
    fn default() -> Self {
        Self::new(DEFAULT_DATA_DIR, DEFAULT_RUN_DIR)
    }
}

impl Layout {
    pub fn new(data_dir: impl Into<PathBuf>, run_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            run_dir: run_dir.into(),
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn database(&self) -> PathBuf {
        self.data_dir.join("hub.db")
    }

    pub fn layout_version_file(&self) -> PathBuf {
        self.data_dir.join("layout_version")
    }

    /// An unpacked bundle. Read-only after extraction.
    pub fn bundle(&self, space: SpaceId, bundle: BundleId) -> PathBuf {
        self.data_dir
            .join("bundles")
            .join(space.to_string())
            .join(bundle.to_string())
    }

    /// An environment. Read-only after its build. `key` must be a single
    /// path component; an environment key is a hexadecimal hash.
    pub fn environment(&self, key: &str) -> PathBuf {
        assert!(
            is_component(key),
            "an environment key is one path component"
        );
        self.data_dir.join("envs").join(key)
    }

    /// A build directory with its private cache. Removed after the build.
    pub fn build(&self, build: BuildId) -> PathBuf {
        self.data_dir.join("builds").join(build.to_string())
    }

    /// A space's writable data directory, kept across versions.
    pub fn space_data(&self, space: SpaceId) -> PathBuf {
        self.data_dir
            .join("spaces")
            .join(space.to_string())
            .join("data")
    }

    pub fn instance_logs(&self) -> PathBuf {
        self.data_dir.join("logs/instances")
    }

    pub fn build_logs(&self) -> PathBuf {
        self.data_dir.join("logs/builds")
    }

    pub fn deployment_logs(&self) -> PathBuf {
        self.data_dir.join("logs/deployments")
    }

    /// An instance's runtime directory: its metadata file, environment file
    /// and socket. Cleared at boot together with the instance's unit.
    pub fn instance_run_dir(&self, instance: &InstanceId) -> PathBuf {
        self.run_dir.join("i").join(instance.as_str())
    }

    pub fn instance_socket(&self, instance: &InstanceId) -> PathBuf {
        self.instance_run_dir(instance).join(SOCKET_NAME)
    }

    /// The runtime directory of a build on the systemd backend. It holds
    /// the Unix socket of the build's proxy and is all a build unit sees
    /// of the Hub.
    pub fn build_run_dir(&self, build: BuildId) -> PathBuf {
        self.run_dir.join("b").join(build.to_string())
    }

    /// The Unix socket of a build's proxy on the systemd backend. A build
    /// unit has no network at all; a relay inside it carries its proxy
    /// connections to this socket.
    pub fn build_proxy_socket(&self, build: BuildId) -> PathBuf {
        self.build_run_dir(build).join(BUILD_PROXY_SOCKET_NAME)
    }
}

/// The systemd unit of an instance.
pub fn instance_unit(instance: &InstanceId) -> String {
    format!("openseat-i-{instance}.service")
}

/// The systemd unit of an environment build.
pub fn build_unit(build: BuildId) -> String {
    format!("openseat-b-{build}.service")
}

fn is_component(text: &str) -> bool {
    !text.is_empty() && text != "." && text != ".." && !text.contains(['/', '\0'])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_layout_matches_the_specification() {
        let l = Layout::default();
        let space = SpaceId::new();
        let bundle = BundleId::new();
        assert_eq!(l.database(), Path::new("/var/lib/openseat/hub.db"));
        assert_eq!(
            l.bundle(space, bundle),
            PathBuf::from(format!("/var/lib/openseat/bundles/{space}/{bundle}"))
        );
        assert_eq!(
            l.space_data(space),
            PathBuf::from(format!("/var/lib/openseat/spaces/{space}/data"))
        );
        assert_eq!(
            l.environment("ab12"),
            Path::new("/var/lib/openseat/envs/ab12")
        );
        assert_eq!(
            l.instance_logs(),
            Path::new("/var/lib/openseat/logs/instances")
        );
    }

    #[test]
    fn a_socket_path_fits_the_limit_of_a_unix_socket() {
        let id = InstanceId::new();
        let socket = Layout::default().instance_socket(&id);
        assert_eq!(socket, PathBuf::from(format!("/run/openseat/i/{id}/s")));
        assert!(socket.as_os_str().len() < 107);
        assert_eq!(instance_unit(&id), format!("openseat-i-{id}.service"));
    }

    #[test]
    #[should_panic(expected = "one path component")]
    fn an_environment_key_cannot_leave_its_directory() {
        let _ = Layout::default().environment("../../etc");
    }
}
