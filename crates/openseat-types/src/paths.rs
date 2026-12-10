//! Where things are on the host. One definition, used by the Hub and the
//! helper, so that the two cannot disagree.

use crate::id::{BuildId, BundleId, ForeignBundleId, InstanceId, OutputId, RunId, SpaceId};
use std::path::{Path, PathBuf};

/// The data-directory layout version this release writes and accepts.
pub const LAYOUT_VERSION: u32 = 1;

pub const DEFAULT_CONFIG_FILE: &str = "/etc/openseat/hub.toml";
pub const DEFAULT_DATA_DIR: &str = "/var/lib/openseat";
pub const DEFAULT_KEYS_DIR: &str = "/etc/openseat/keys";
pub const DEFAULT_RUN_DIR: &str = "/run/openseat";
/// Where the operator's own content types are, unless
/// `content_types.dir` names another directory.
pub const DEFAULT_CONTENT_TYPES_DIR: &str = "/etc/openseat/content-types";

/// The name of an instance's socket inside its runtime directory. One
/// character, to keep socket paths short.
pub const SOCKET_NAME: &str = "s";

/// The name of a build proxy's socket inside the build's runtime directory.
pub const BUILD_PROXY_SOCKET_NAME: &str = "p";

/// The name of a unit's Hub socket inside its directory.
pub const HUB_SOCKET_NAME: &str = "s";

/// The port a build's programs find their proxy on, on the loopback
/// address of the build unit's own, otherwise empty, network namespace
/// (systemd backend). Nothing outside the unit can reach it.
pub const BUILD_RELAY_PORT: u16 = 3128;

/// The directories of one Hub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    data_dir: PathBuf,
    run_dir: PathBuf,
    /// Where the member's lock is, when it is not in `run_dir`
    /// (`node.runtime_dir`, C116(3)).
    lock_dir: Option<PathBuf>,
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
            lock_dir: None,
        }
    }

    /// The same layout with the member's lock in `dir`
    /// (`node.runtime_dir`, C116(3)). Nothing else moves.
    #[must_use]
    pub fn with_lock_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.lock_dir = Some(dir.into());
        self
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

    /// The held foreign bundles of a space (stage 3b).
    pub fn held_dir(&self, space: SpaceId) -> PathBuf {
        self.data_dir.join("held").join(space.to_string())
    }

    /// A held foreign bundle: the archive as it was uploaded.
    pub fn held(&self, space: SpaceId, bundle: ForeignBundleId) -> PathBuf {
        self.held_dir(space).join(format!("{bundle}.tar.gz"))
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

    /// The tree of an environment of the content key `key` that the claim
    /// `claim` built (stage 5, C97): `<key>.<claim>`, or `<key>` for an
    /// environment built before claims had numbers.
    pub fn environment_tree(&self, key: &str, claim: Option<i64>) -> PathBuf {
        self.environment(&tree_name(key, claim))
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

    /// The neutral form of a space's data while it moves between
    /// backends (C78): a tree of the Hub's user. `moving` itself is the
    /// Hub's, mode 0700 (`packaging/openseat.tmpfiles`).
    pub fn moving(&self, space: SpaceId) -> PathBuf {
        self.moving_dir().join(space.to_string())
    }

    /// Where the neutral forms of moving spaces are.
    pub fn moving_dir(&self) -> PathBuf {
        self.data_dir.join("moving")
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

    /// Where each member writes its file: `members/<member id>` holds
    /// the value `proof` of the member's row. A joining node proves by
    /// it that it sees the directory the other members see (stage 5,
    /// C68, C104).
    pub fn members_dir(&self) -> PathBuf {
        self.data_dir.join("members")
    }

    /// The lock file that a Hub holds locked for its life, in the local
    /// runtime directory (stage 5, C93). Never removed.
    pub fn member_lock(&self) -> PathBuf {
        self.lock_dir().join("member.lock")
    }

    /// The directory of the member's lock: `node.runtime_dir` when it is
    /// set, else the runtime directory.
    pub fn lock_dir(&self) -> &Path {
        self.lock_dir.as_deref().unwrap_or(&self.run_dir)
    }

    /// The runtime directory.
    pub fn run_dir(&self) -> &Path {
        &self.run_dir
    }

    /// An instance's runtime directory: its metadata file, environment file
    /// and socket. Cleared at boot together with the instance's unit.
    pub fn instance_run_dir(&self, instance: &InstanceId) -> PathBuf {
        self.run_dir.join("i").join(instance.as_str())
    }

    pub fn instance_socket(&self, instance: &InstanceId) -> PathBuf {
        self.instance_run_dir(instance).join(SOCKET_NAME)
    }

    /// The directory of a unit's Hub socket: an instance's or a run's,
    /// named by its instance id. It belongs to the Hub's user, which binds
    /// the socket in it; the helper gives it the space's group, mode 0750,
    /// and makes it visible, read-only, to that one unit (S2B-24).
    pub fn hub_socket_dir(&self, instance: &InstanceId) -> PathBuf {
        self.hub_socket_root().join(instance.as_str())
    }

    /// Where the directories of the Hub sockets are.
    pub fn hub_socket_root(&self) -> PathBuf {
        self.run_dir.join("h")
    }

    /// The Hub socket of a unit, as the unit sees it: the same path.
    pub fn hub_socket(&self, instance: &InstanceId) -> PathBuf {
        self.hub_socket_dir(instance).join(HUB_SOCKET_NAME)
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

    /// The directory of one run while it is going: its writable copy of
    /// the bundle and the output it writes. Removed when the run is
    /// finished.
    pub fn run_scratch(&self, run: RunId) -> PathBuf {
        self.data_dir.join("runs").join(run.to_string())
    }

    /// A run's writable copy of its bundle, for a type that asks for one.
    pub fn run_work(&self, run: RunId) -> PathBuf {
        self.run_scratch(run).join(RUN_WORK_NAME)
    }

    /// Where a run writes its output: the `{output}` placeholder.
    pub fn run_output(&self, run: RunId) -> PathBuf {
        self.run_scratch(run).join(RUN_OUTPUT_NAME)
    }

    /// The published outputs of a space.
    pub fn outputs(&self, space: SpaceId) -> PathBuf {
        self.data_dir.join("outputs").join(space.to_string())
    }

    /// One published output. Read-only, owned by the Hub's user. An
    /// output's id is the id of the run that produced it.
    pub fn output(&self, space: SpaceId, output: OutputId) -> PathBuf {
        self.outputs(space).join(output.to_string())
    }

    pub fn run_logs(&self) -> PathBuf {
        self.data_dir.join("logs/runs")
    }

    /// A run's runtime directory: its environment file and the directory
    /// its result is written to. A run has an instance id of its own.
    pub fn run_run_dir(&self, instance: &InstanceId) -> PathBuf {
        self.run_dir.join("r").join(instance.as_str())
    }

    /// The directory a run's unit writes its result file to when it ends.
    /// Owned by root; the run's own processes cannot write to it.
    pub fn run_result_dir(&self, instance: &InstanceId) -> PathBuf {
        self.run_run_dir(instance).join(RUN_RESULT_DIR_NAME)
    }
}

/// Names inside a run's scratch and runtime directories.
pub const RUN_WORK_NAME: &str = "work";

/// In a run's directory on the `systemd` backend: a file of root that
/// holds the run's id and the instance id the run's unit was started
/// under ([`run_started_text`]). It is written before anything in the
/// directory is given to the space's user, and it is on the disk, so it
/// is still there after a restart of the host.
pub const RUN_STARTED_FILE_NAME: &str = "started";

/// More than the longest content of the file [`RUN_STARTED_FILE_NAME`].
pub const RUN_STARTED_MAX_BYTES: u64 = 128;

/// The content of the file [`RUN_STARTED_FILE_NAME`]: the run's id, a
/// space, the instance id and a line end. The run's id is in it because
/// the directory around the file belongs to the Hub's user, who could
/// move the file of one run into the directory of another. The line end
/// shows that the file is whole.
pub fn run_started_text(run: RunId, instance: &InstanceId) -> String {
    format!("{run} {instance}\n")
}

/// What a file [`RUN_STARTED_FILE_NAME`] says, if it is of the form
/// [`run_started_text`] writes. Anything else says nothing: an empty
/// file, one that was cut off, one with an instance id alone.
pub fn parse_run_started(content: &[u8]) -> Option<(RunId, InstanceId)> {
    let text = std::str::from_utf8(content).ok()?;
    let (run, instance) = text.strip_suffix('\n')?.split_once(' ')?;
    Some((run.parse().ok()?, instance.parse().ok()?))
}
pub const RUN_OUTPUT_NAME: &str = "output";
pub const RUN_RESULT_DIR_NAME: &str = "result";
/// The file a run's unit leaves when it ends.
pub const RUN_RESULT_FILE_NAME: &str = "result";

/// The systemd unit of a run.
pub fn run_unit(instance: &InstanceId) -> String {
    format!("openseat-r-{instance}.service")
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
    fn the_record_of_a_runs_start_names_the_run_and_its_instance_id() {
        let (run, instance) = (RunId::new(), InstanceId::new());
        let text = run_started_text(run, &instance);
        assert!((text.len() as u64) < RUN_STARTED_MAX_BYTES);
        assert_eq!(
            parse_run_started(text.as_bytes()),
            Some((run, instance.clone()))
        );
        // A file that is empty, cut off anywhere, of the form that held
        // the instance id alone, or with anything added says nothing.
        for cut in 0..text.len() {
            assert_eq!(parse_run_started(&text.as_bytes()[..cut]), None, "{cut}");
        }
        for other in [
            instance.to_string(),
            format!("{instance}\n"),
            format!("{run}\n"),
            format!("{run}  {instance}\n"),
            format!("{run} {instance}\n\n"),
            format!("{run} {instance} x\n"),
            format!(" {run} {instance}\n"),
            format!("{instance} {run}\n"),
        ] {
            assert_eq!(parse_run_started(other.as_bytes()), None, "{other:?}");
        }
        assert_eq!(parse_run_started(&[0xff, b' ', 0xff, b'\n']), None);
    }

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
            l.moving(space),
            PathBuf::from(format!("/var/lib/openseat/moving/{space}"))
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
    fn the_paths_of_a_run_are_fixed() {
        let l = Layout::default();
        let run = RunId::new();
        let space = SpaceId::new();
        let id = InstanceId::new();
        assert_eq!(
            l.run_work(run),
            PathBuf::from(format!("/var/lib/openseat/runs/{run}/work"))
        );
        assert_eq!(
            l.run_output(run),
            PathBuf::from(format!("/var/lib/openseat/runs/{run}/output"))
        );
        let output: OutputId = run.to_string().parse().unwrap();
        assert_eq!(
            l.output(space, output),
            PathBuf::from(format!("/var/lib/openseat/outputs/{space}/{run}"))
        );
        assert_eq!(
            l.run_result_dir(&id),
            PathBuf::from(format!("/run/openseat/r/{id}/result"))
        );
        assert_eq!(run_unit(&id), format!("openseat-r-{id}.service"));
        assert_eq!(l.run_logs(), Path::new("/var/lib/openseat/logs/runs"));
    }

    #[test]
    #[should_panic(expected = "one path component")]
    fn an_environment_key_cannot_leave_its_directory() {
        let _ = Layout::default().environment("../../etc");
    }
}

/// The name of an environment's tree: `<key>.<claim number>`, or the
/// bare `key` where there is no claim (C97).
pub fn tree_name(key: &str, claim: Option<i64>) -> String {
    match claim {
        Some(number) => format!("{key}.{number}"),
        None => key.to_owned(),
    }
}

/// An environment's content key (64 lower-case hexadecimal digits) and
/// the number of the claim that built the tree, from the tree's name;
/// `None` for a name that is neither `<key>` nor `<key>.<number>`.
pub fn parse_tree_name(name: &str) -> Option<(&str, Option<i64>)> {
    let (key, claim) = match name.split_once('.') {
        Some((key, number)) => {
            let plain = !number.is_empty()
                && number.len() <= 18
                && number.bytes().all(|b| b.is_ascii_digit())
                && !number.starts_with('0');
            (key, Some(number.parse::<i64>().ok().filter(|_| plain)?))
        }
        None => (name, None),
    };
    let key_ok = key.len() == 64
        && key
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    key_ok.then_some((key, claim))
}

#[cfg(test)]
mod tree_name_tests {
    use super::*;

    #[test]
    fn a_tree_is_named_by_its_key_and_the_claim() {
        let key = "ab".repeat(32);
        assert_eq!(tree_name(&key, None), key);
        assert_eq!(tree_name(&key, Some(3)), format!("{key}.3"));
        assert_eq!(parse_tree_name(&key), Some((key.as_str(), None)));
        assert_eq!(
            parse_tree_name(&format!("{key}.12")),
            Some((key.as_str(), Some(12)))
        );
        for bad in [
            format!("{key}."),
            format!("{key}.0"),
            format!("{key}.01"),
            format!("{key}.-1"),
            format!("{key}.1.2"),
            format!("{key}.x"),
            format!("{key}.1234567890123456789"),
            format!("{}.1", "AB".repeat(32)),
            "ab.1".to_owned(),
        ] {
            assert_eq!(parse_tree_name(&bad), None, "{bad}");
        }
    }
}
