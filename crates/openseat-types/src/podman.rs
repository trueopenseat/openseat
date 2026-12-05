//! The constants of the `podman` kind (stage 4, piece 4.3-E): where its
//! socket, its trees and its files are, who owns them, and the defaults of
//! its configuration.
//!
//! Nothing here changes a path of the package or of the `systemd` kind
//! (C88): [`crate::paths::Layout`] is unchanged. Everything below is made by
//! the set-up script that `openseat-hub containers setup --print` prints,
//! which root runs once (C70, C89).

use std::path::{Path, PathBuf};

/// The runtime's API socket, served by the runtime user's `podman.socket`.
pub const DEFAULT_SOCKET: &str = "/run/openseat-podman/podman.sock";
/// The directory of the default socket: `openseat-runtime:openseat 0750`,
/// made by the set-up's `tmpfiles.d` file at every boot (C70, A8, A9).
pub const SOCKET_DIR: &str = "/run/openseat-podman";
/// The user that runs Podman and every container (C70).
pub const DEFAULT_RUNTIME_USER: &str = "openseat-runtime";
/// The runtime user's primary group, made by the set-up (C88). The group
/// of the kind's directories that the runtime passes through.
pub const RUNTIME_GROUP: &str = "openseat-runtime";
/// The runtime user's home: Podman's storage, 0700.
pub const RUNTIME_HOME: &str = "/var/lib/openseat-runtime";
/// The Hub's user and group, as the package makes them.
pub const HUB_USER: &str = "openseat";
pub const HUB_GROUP: &str = "openseat";
/// The set-up's record: its version alone, one line (C83).
pub const SETUP_FILE: &str = "/etc/openseat/podman-setup";
/// The version of the set-up. A Hub establishes its protections again
/// when the recorded version differs (C83).
pub const SETUP_VERSION: u32 = 1;
/// The one `containers.conf` Podman reads (C113): root's, mode 0644,
/// written by the set-up. The runtime user's `podman.service` sets
/// `CONTAINERS_CONF` to it, so that Podman reads no other system or user
/// configuration file. 4.3-F compares it with what `info` reports, where
/// `info` reports it.
pub const CONTAINERS_CONF: &str = "/etc/openseat/podman-containers.conf";
/// The shim, mounted read-only into every container (C82).
pub const SHIM_PATH: &str = "/usr/lib/openseat/shim";
/// The system-call filter of every container (C101).
pub const SECCOMP_PATH: &str = "/usr/lib/openseat/seccomp.json";
/// The kind's tree on disk (C89).
pub const DATA_ROOT: &str = "/var/lib/openseat-podman";
/// The kind's tree of runtime directories (C89).
pub const RUN_ROOT: &str = "/run/openseat-ctr";
/// The set-up's own `tmpfiles.d` file, which makes [`TREE_MODES`].
pub const TMPFILES_FILE: &str = "/etc/tmpfiles.d/openseat-podman.conf";
/// Container-side ids of spaces, inclusive (`[backends.podman] space_uids`).
pub const DEFAULT_SPACE_UIDS: (u32, u32) = (10000, 60000);
/// Container-side ids of running builds, inclusive (`build_uids`).
pub const DEFAULT_BUILD_UIDS: (u32, u32) = (9000, 9999);
/// How many subordinate user and group ids the runtime user gets (C70).
pub const SUBID_COUNT: u32 = 65536;
/// Where the set-up starts to look for a free subordinate range: the
/// range starts at this number plus a multiple of [`SUBID_COUNT`] (C70).
pub const SUBID_FLOOR: u32 = 1_000_000;
/// The tag that keeps an image a stored version needs (C81).
pub const KEEP_TAG_PREFIX: &str = "localhost/openseat/keep:";
/// The Podman version every experiment ran on (C100). The 4.9 series is
/// accepted.
pub const TESTED_VERSION: &str = "4.9.3";

/// Who owns a path of the kind, or is its group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Party {
    /// `root`, user or group.
    Root,
    /// The Hub's user [`HUB_USER`], or its group [`HUB_GROUP`].
    Hub,
    /// The runtime user (configured, [`DEFAULT_RUNTIME_USER`] by default),
    /// or its group [`RUNTIME_GROUP`].
    Runtime,
}

impl Party {
    /// The user's name, given the configured runtime user.
    pub fn user(self, runtime_user: &str) -> &str {
        match self {
            Party::Root => "root",
            Party::Hub => HUB_USER,
            Party::Runtime => runtime_user,
        }
    }

    /// The group's name.
    pub const fn group(self) -> &'static str {
        match self {
            Party::Root => "root",
            Party::Hub => HUB_GROUP,
            Party::Runtime => RUNTIME_GROUP,
        }
    }
}

/// Every directory the set-up's `tmpfiles.d` file makes: path, owner,
/// group, mode (C89, and C70's socket directory). `check` verifies the
/// same (C106).
pub const TREE_MODES: [(&str, Party, Party, u32); 9] = [
    (SOCKET_DIR, Party::Runtime, Party::Hub, 0o750),
    (DATA_ROOT, Party::Root, Party::Root, 0o711),
    (
        "/var/lib/openseat-podman/data",
        Party::Runtime,
        Party::Runtime,
        0o700,
    ),
    (
        "/var/lib/openseat-podman/transfer",
        Party::Hub,
        Party::Runtime,
        0o2730,
    ),
    (
        "/var/lib/openseat-podman/logs",
        Party::Hub,
        Party::Runtime,
        0o710,
    ),
    (RUN_ROOT, Party::Hub, Party::Runtime, 0o710),
    ("/run/openseat-ctr/i", Party::Hub, Party::Runtime, 0o710),
    ("/run/openseat-ctr/h", Party::Hub, Party::Runtime, 0o710),
    ("/run/openseat-ctr/b", Party::Hub, Party::Runtime, 0o710),
];

/// The kind's directories, from its two roots (C89).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trees {
    /// `data`: spaces, bundles, environments and runs, the runtime's.
    pub data: PathBuf,
    /// `transfer`: the Hub's operation directories (C90).
    pub transfer: PathBuf,
    /// `logs`: the log files the containers append to (C96).
    pub logs: PathBuf,
    /// `i`: runtime directories of instances and runs.
    pub run_i: PathBuf,
    /// `h`: the Hub socket's directories.
    pub run_h: PathBuf,
    /// `b`: the build proxies' directories.
    pub run_b: PathBuf,
}

impl Trees {
    /// The trees under other roots: for tests.
    pub fn at(data_root: &Path, run_root: &Path) -> Self {
        Self {
            data: data_root.join("data"),
            transfer: data_root.join("transfer"),
            logs: data_root.join("logs"),
            run_i: run_root.join("i"),
            run_h: run_root.join("h"),
            run_b: run_root.join("b"),
        }
    }
}

impl Default for Trees {
    /// The trees under [`DATA_ROOT`] and [`RUN_ROOT`].
    fn default() -> Self {
        Self::at(Path::new(DATA_ROOT), Path::new(RUN_ROOT))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tree_table_is_the_trees_and_the_socket_directory() {
        let trees = Trees::default();
        let mut expected = vec![
            PathBuf::from(SOCKET_DIR),
            PathBuf::from(DATA_ROOT),
            trees.data,
            trees.transfer,
            trees.logs,
            PathBuf::from(RUN_ROOT),
            trees.run_i,
            trees.run_h,
            trees.run_b,
        ];
        let mut listed: Vec<PathBuf> = TREE_MODES.iter().map(|t| PathBuf::from(t.0)).collect();
        expected.sort();
        listed.sort();
        assert_eq!(listed, expected);
        assert_eq!(
            Path::new(DEFAULT_SOCKET).parent(),
            Some(Path::new(SOCKET_DIR))
        );
    }

    #[test]
    fn the_modes_are_those_of_c89() {
        let mode = |p: &str| {
            TREE_MODES
                .iter()
                .find(|t| t.0 == p)
                .map(|t| (t.1, t.2, t.3))
        };
        assert_eq!(mode(DATA_ROOT), Some((Party::Root, Party::Root, 0o711)));
        assert_eq!(
            mode("/var/lib/openseat-podman/transfer"),
            Some((Party::Hub, Party::Runtime, 0o2730))
        );
        assert_eq!(mode(SOCKET_DIR), Some((Party::Runtime, Party::Hub, 0o750)));
        // Nobody else enters any of them.
        assert!(
            TREE_MODES
                .iter()
                .all(|t| t.3 & 0o007 == 0 || t.0 == DATA_ROOT)
        );
        assert_eq!(Party::Runtime.user("x"), "x");
        assert_eq!(Party::Runtime.group(), RUNTIME_GROUP);
    }

    #[test]
    fn nothing_is_inside_the_package_paths() {
        for (path, ..) in TREE_MODES {
            for package in ["/var/lib/openseat", "/run/openseat", "/etc/openseat"] {
                assert!(!Path::new(path).starts_with(package), "{path}");
            }
        }
    }
}
