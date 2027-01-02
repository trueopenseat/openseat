//! Where things are on the host. One definition, used by the Hub and the
//! helper, so that the two cannot disagree.

use crate::id::{
    BuildId, BundleId, ForeignBundleId, InstanceId, OutputId, RunId, SpaceId, VolumeId,
};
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

/// The name of the directory of volumes inside the data directory, where
/// `storage.volumes_dir` is not set (GX-67).
pub const VOLUMES_DIR_NAME: &str = "volumes";

/// The port a build's programs find their proxy on, on the loopback
/// address of the build unit's own, otherwise empty, network namespace
/// (systemd backend). Nothing outside the unit can reach it.
pub const BUILD_RELAY_PORT: u16 = 3128;

/// `path` with `.` left out and `..` resolved in its text alone: no link is
/// looked at. For comparing the paths of a configuration.
pub fn lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            // At the root, `..` stays at the root: `pop` does nothing there.
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

/// The directories of one Hub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    data_dir: PathBuf,
    run_dir: PathBuf,
    /// Where the member's lock is, when it is not in `run_dir`
    /// (`node.runtime_dir`, C116(3)).
    lock_dir: Option<PathBuf>,
    /// Where `hub.db` is, when it is not in `data_dir` (`server.state_dir`).
    state_dir: Option<PathBuf>,
    /// Where volumes are, when not in `data_dir/volumes`
    /// (`storage.volumes_dir`, GX-67).
    volumes_dir: Option<PathBuf>,
    /// The names of the `systemd` kind's units, accounts and sockets
    /// (C156): the default prefix unless `isolation.namespace` is set.
    prefix: Prefix,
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
            state_dir: None,
            volumes_dir: None,
            prefix: Prefix::default(),
        }
    }

    /// The layout of an installation with `prefix` whose runtime
    /// directory is the prefix's own, `/run/P` (C156(5)).
    pub fn for_prefix(data_dir: impl Into<PathBuf>, prefix: &Prefix) -> Self {
        Self::new(data_dir, prefix.run_dir()).with_prefix(prefix.clone())
    }

    /// The same layout with the names of `prefix`. The runtime directory
    /// does not move.
    #[must_use]
    pub fn with_prefix(mut self, prefix: Prefix) -> Self {
        self.prefix = prefix;
        self
    }

    /// The prefix of the installation's unit, account and socket names.
    pub fn prefix(&self) -> &Prefix {
        &self.prefix
    }

    /// The same layout with the member's lock in `dir`
    /// (`node.runtime_dir`, C116(3)). Nothing else moves.
    #[must_use]
    pub fn with_lock_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.lock_dir = Some(dir.into());
        self
    }

    /// The same layout with the database in `dir` (`server.state_dir`).
    /// Nothing else moves.
    #[must_use]
    pub fn with_state_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.state_dir = Some(dir.into());
        self
    }

    /// The same layout with the volumes in `dir` (`storage.volumes_dir`).
    /// Nothing else moves.
    #[must_use]
    pub fn with_volumes_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.volumes_dir = Some(dir.into());
        self
    }

    /// The directory of every volume (GX-67): `volumes` in the data
    /// directory unless `storage.volumes_dir` is set.
    pub fn volumes_dir(&self) -> PathBuf {
        self.volumes_dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join(VOLUMES_DIR_NAME))
    }

    /// The directory of a volume of the `process` kind (GX-26).
    pub fn process_volume(&self, id: VolumeId) -> PathBuf {
        self.volumes_dir().join("process").join(id.to_string())
    }

    /// The directory of a volume of the `systemd` kind, which only the
    /// helper makes (GX-25).
    pub fn systemd_volume(&self, id: VolumeId) -> PathBuf {
        self.volumes_dir().join("systemd").join(id.to_string())
    }

    /// The directory of a volume of the `podman` entry `backend` (GX-27).
    pub fn podman_volume(&self, backend: &str, id: VolumeId) -> PathBuf {
        self.volumes_dir()
            .join("podman")
            .join(backend)
            .join(id.to_string())
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn database(&self) -> PathBuf {
        self.state_dir
            .as_deref()
            .unwrap_or(&self.data_dir)
            .join("hub.db")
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

    /// Where what Rust builds keep for later ones is (RS-22). It and all
    /// below it are the Hub's own, mode 0700.
    fn cargo_cache(&self) -> PathBuf {
        self.data_dir.join("cache/cargo")
    }

    /// The crates that builds downloaded: `<sha256>.crate` each. They are
    /// source and are checked at each use, so that they have no part for a
    /// backend or a platform.
    pub fn cargo_archives(&self) -> PathBuf {
        self.cargo_cache().join("archives")
    }

    /// Where the crates that one build downloaded are put before the Hub has
    /// looked at them. Removed afterwards.
    pub fn cargo_incoming(&self, build: BuildId) -> PathBuf {
        self.cargo_all_incoming().join(build.to_string())
    }

    /// Where the directories of [`Layout::cargo_incoming`] are.
    pub fn cargo_all_incoming(&self) -> PathBuf {
        self.cargo_cache().join("incoming")
    }

    /// The crates that were unpacked for one build, which the build reads and
    /// does not write. They are beside its scratch directory and not in it: by
    /// then that is another user's. Removed after the build.
    pub fn cargo_crates(&self, build: BuildId) -> PathBuf {
        self.cargo_all_crates().join(build.to_string())
    }

    /// Where the directories of [`Layout::cargo_crates`] are.
    pub fn cargo_all_crates(&self) -> PathBuf {
        self.cargo_cache().join("crates")
    }

    /// The `target` directories kept for a space, `<slot>` each.
    pub fn cargo_targets(&self, space: SpaceId) -> PathBuf {
        self.cargo_all_targets().join(space.to_string())
    }

    /// Where the directories of [`Layout::cargo_targets`] are.
    pub fn cargo_all_targets(&self) -> PathBuf {
        self.cargo_cache().join("targets")
    }

    /// Where a directory of the cache is renamed to before it is removed, so
    /// that no build takes one that is half gone.
    pub fn cargo_removing(&self) -> PathBuf {
        self.cargo_cache().join("removing")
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

/// The longest `isolation.namespace`.
pub const NAMESPACE_MAX_LEN: usize = 8;

/// Why `text` is not a namespace (C156(1)): one to eight small letters and
/// digits, the first a letter. `None` when it is one.
pub fn namespace_problem(text: &str) -> Option<&'static str> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || bytes.len() > NAMESPACE_MAX_LEN {
        return Some("must be 1 to 8 characters long");
    }
    if !bytes[0].is_ascii_lowercase() {
        return Some("must start with a small letter");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    {
        return Some("may hold only small letters and digits");
    }
    None
}

/// The one prefix of an installation of the `systemd` kind on a host
/// (C156): `openseat` without `isolation.namespace`, and
/// `openseat-ns-<namespace>` with it. Every name and path of the kind that
/// the host sees is made from it: the units `P-i-`, `P-r-`, `P-b-`, `P-p-`
/// and `P-n-`, the deadline timers `dl-P-`, the unit users `P-u<id>`, the
/// runtime directory `/run/P`, the network namespaces `/run/P-netns` and
/// the helper's socket `/run/P-helper/helper.sock`. Without a namespace
/// each is what it was before the key existed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Prefix {
    namespace: Option<String>,
}

/// The first part of every name of the default prefix.
const BASE_NAME: &str = "openseat";

impl Prefix {
    /// The prefix of `namespace`, or the default one for `None`.
    pub fn new(namespace: Option<&str>) -> Result<Self, String> {
        if let Some(text) = namespace
            && let Some(problem) = namespace_problem(text)
        {
            return Err(format!("the namespace `{text}` {problem}"));
        }
        Ok(Self {
            namespace: namespace.map(str::to_owned),
        })
    }

    /// The namespace, if there is one.
    pub fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    /// P: `openseat`, or `openseat-ns-<namespace>`.
    pub fn name(&self) -> String {
        match &self.namespace {
            Some(namespace) => format!("{BASE_NAME}-ns-{namespace}"),
            None => BASE_NAME.to_owned(),
        }
    }

    /// The start of the name of every unit of one kind (`i`, `r`, `b`, `p`
    /// or `n`): `P-<kind>-`.
    pub fn kind_start(&self, kind: char) -> String {
        format!("{}-{kind}-", self.name())
    }

    /// The runtime directory, `/run/P`.
    pub fn run_dir(&self) -> PathBuf {
        Path::new("/run").join(self.name())
    }

    /// Where the network namespaces are bound, `/run/P-netns`.
    pub fn netns_dir(&self) -> PathBuf {
        Path::new("/run").join(format!("{}-netns", self.name()))
    }

    /// The directory of the helper's socket, `/run/P-helper`. Directly
    /// under `/run`, where only root makes entries (C156(2)).
    pub fn helper_socket_dir(&self) -> PathBuf {
        Path::new("/run").join(format!("{}-helper", self.name()))
    }

    /// The helper's socket, `/run/P-helper/helper.sock`. Derived, never
    /// configured: no setting can send a Hub to a socket another user made.
    pub fn helper_socket(&self) -> PathBuf {
        self.helper_socket_dir().join("helper.sock")
    }

    /// The name of a unit user's account, `P-u<id>`.
    pub fn account_name(&self, id: u32) -> String {
        format!("{}-u{id}", self.name())
    }

    /// What every deadline timer of this prefix starts with, `dl-P-`.
    pub fn timer_start(&self) -> String {
        format!("dl-{}-", self.name())
    }

    /// The systemd pattern of every service of this prefix, `P-*.service`,
    /// and of one kind, `P-<kind>-*.service`. A namespace's units do not
    /// match the default's pattern of a kind, and the default's pattern
    /// `openseat-*` is all of them: `every_unit` collects ids in use, and
    /// more is safer.
    pub fn kind_pattern(&self, kind: char) -> String {
        format!("{}*.service", self.kind_start(kind))
    }

    /// The systemd unit of a run.
    pub fn run_unit(&self, instance: &InstanceId) -> String {
        format!("{}{instance}.service", self.kind_start('r'))
    }

    /// The systemd unit of an instance.
    pub fn instance_unit(&self, instance: &InstanceId) -> String {
        format!("{}{instance}.service", self.kind_start('i'))
    }

    /// The systemd unit of an environment build.
    pub fn build_unit(&self, build: BuildId) -> String {
        format!("{}{build}.service", self.kind_start('b'))
    }

    /// The instance id of a unit name of the form [`Self::instance_unit`]
    /// makes, or the run's of [`Self::run_unit`]'s.
    pub fn instance_of_unit(&self, unit: &str) -> Option<InstanceId> {
        self.id_of(unit, 'i', |id: &InstanceId| self.instance_unit(id))
    }

    /// The instance id of a run's unit name.
    pub fn run_of_unit(&self, unit: &str) -> Option<InstanceId> {
        self.id_of(unit, 'r', |id: &InstanceId| self.run_unit(id))
    }

    fn id_of<T: std::str::FromStr>(
        &self,
        unit: &str,
        kind: char,
        again: impl Fn(&T) -> String,
    ) -> Option<T> {
        let id = unit
            .strip_prefix(&self.kind_start(kind))?
            .strip_suffix(".service")?
            .parse::<T>()
            .ok()?;
        (again(&id) == unit).then_some(id)
    }

    /// Whether a unit name is that of a run of this prefix.
    pub fn is_run_unit(&self, unit: &str) -> bool {
        self.run_of_unit(unit).is_some()
    }

    /// Whether a unit name is that of an instance of this prefix.
    pub fn is_instance_unit(&self, unit: &str) -> bool {
        self.instance_of_unit(unit).is_some()
    }

    /// Whether a unit name is that of a build of this prefix.
    pub fn is_build_unit(&self, unit: &str) -> bool {
        self.id_of(unit, 'b', |id: &BuildId| self.build_unit(*id))
            .is_some()
    }

    /// Whether a unit name is one of this installation's Hub: an
    /// instance's, a build's or a run's, of this prefix and no other. A
    /// unit of another prefix is not the Hub's (C156(3)).
    pub fn is_hub_unit(&self, unit: &str) -> bool {
        self.is_run_unit(unit) || self.is_instance_unit(unit) || self.is_build_unit(unit)
    }
}

fn is_component(text: &str) -> bool {
    !text.is_empty() && text != "." && text != ".." && !text.contains(['/', '\0'])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn namespaced(namespace: &str) -> Prefix {
        Prefix::new(Some(namespace)).unwrap()
    }

    /// The upgrade test (C156(8)): without the key every derived name and
    /// path is what it was before the key existed.
    #[test]
    fn without_a_namespace_every_name_and_path_is_what_it_was() {
        let prefix = Prefix::default();
        let (instance, build) = (InstanceId::new(), BuildId::new());
        assert_eq!(prefix.name(), "openseat");
        assert_eq!(prefix.run_dir(), Path::new(DEFAULT_RUN_DIR));
        assert_eq!(prefix.netns_dir(), Path::new("/run/openseat-netns"));
        assert_eq!(
            prefix.helper_socket(),
            Path::new(crate::helper_protocol::HELPER_SOCKET)
        );
        assert_eq!(prefix.account_name(61300), "openseat-u61300");
        assert_eq!(prefix.timer_start(), "dl-openseat-");
        assert_eq!(
            prefix.instance_unit(&instance),
            format!("openseat-i-{instance}.service")
        );
        assert_eq!(
            prefix.run_unit(&instance),
            format!("openseat-r-{instance}.service")
        );
        assert_eq!(
            prefix.build_unit(build),
            format!("openseat-b-{build}.service")
        );
        for (kind, pattern) in [
            ('i', "openseat-i-*.service"),
            ('b', "openseat-b-*.service"),
            ('n', "openseat-n-*.service"),
        ] {
            assert_eq!(prefix.kind_pattern(kind), pattern);
        }
        assert_eq!(prefix.kind_start('p'), "openseat-p-");
        assert_eq!(Layout::default().prefix(), &prefix);
        assert_eq!(
            Layout::for_prefix("/d", &prefix),
            Layout::new("/d", DEFAULT_RUN_DIR)
        );
    }

    #[test]
    fn a_namespace_prefixes_every_name_and_path() {
        let prefix = namespaced("t1");
        let (instance, build) = (InstanceId::new(), BuildId::new());
        assert_eq!(prefix.namespace(), Some("t1"));
        assert_eq!(prefix.name(), "openseat-ns-t1");
        assert_eq!(prefix.run_dir(), Path::new("/run/openseat-ns-t1"));
        assert_eq!(prefix.netns_dir(), Path::new("/run/openseat-ns-t1-netns"));
        assert_eq!(
            prefix.helper_socket(),
            Path::new("/run/openseat-ns-t1-helper/helper.sock")
        );
        assert_eq!(prefix.account_name(61300), "openseat-ns-t1-u61300");
        assert_eq!(prefix.timer_start(), "dl-openseat-ns-t1-");
        assert_eq!(
            prefix.instance_unit(&instance),
            format!("openseat-ns-t1-i-{instance}.service")
        );
        assert_eq!(
            prefix.run_unit(&instance),
            format!("openseat-ns-t1-r-{instance}.service")
        );
        assert_eq!(
            prefix.build_unit(build),
            format!("openseat-ns-t1-b-{build}.service")
        );
        assert_eq!(prefix.kind_pattern('i'), "openseat-ns-t1-i-*.service");
        let layout = Layout::for_prefix("/d", &prefix);
        assert_eq!(layout.run_dir(), Path::new("/run/openseat-ns-t1"));
        assert_eq!(layout.prefix(), &prefix);
    }

    /// The root of the Hub socket directories is below the installation's
    /// own runtime directory: a namespace never reaches `/run/openseat/h`
    /// (C156(5)).
    #[test]
    fn the_hub_socket_root_follows_the_namespace() {
        let instance = InstanceId::new();
        let default = Layout::for_prefix("/d", &Prefix::default());
        assert_eq!(default.hub_socket_root(), Path::new("/run/openseat/h"));
        for name in ["t", "hostile", "t1"] {
            let layout = Layout::for_prefix("/d", &namespaced(name));
            let root = Path::new("/run")
                .join(format!("openseat-ns-{name}"))
                .join("h");
            assert_eq!(layout.hub_socket_root(), root);
            assert_eq!(
                layout.hub_socket_dir(&instance),
                root.join(instance.as_str())
            );
            assert!(layout.hub_socket(&instance).starts_with(&root));
            assert!(!layout.hub_socket(&instance).starts_with("/run/openseat/"));
        }
    }

    /// A name of each kind round-trips under its own prefix and is not the
    /// Hub's under any other: the default's, and two namespaces.
    #[test]
    fn a_unit_name_is_the_hubs_under_its_own_prefix_alone() {
        let prefixes = [Prefix::default(), namespaced("t"), namespaced("hostile")];
        let (instance, build) = (InstanceId::new(), BuildId::new());
        for (at, own) in prefixes.iter().enumerate() {
            let names = [
                own.instance_unit(&instance),
                own.run_unit(&instance),
                own.build_unit(build),
            ];
            assert_eq!(own.instance_of_unit(&names[0]), Some(instance.clone()));
            assert_eq!(own.run_of_unit(&names[1]), Some(instance.clone()));
            assert!(own.is_instance_unit(&names[0]) && own.is_run_unit(&names[1]));
            assert!(own.is_build_unit(&names[2]));
            for name in &names {
                assert!(own.is_hub_unit(name), "{name}");
                for (other_at, other) in prefixes.iter().enumerate() {
                    if other_at != at {
                        assert!(!other.is_hub_unit(name), "{name} is not {}'s", other.name());
                    }
                }
            }
            // A kind is not another kind.
            assert!(!own.is_run_unit(&names[0]) && !own.is_instance_unit(&names[1]));
        }
        // A namespace that is named like a kind does not take the
        // default's units, nor the reverse.
        let i = namespaced("i");
        assert!(!i.is_hub_unit(&Prefix::default().instance_unit(&instance)));
        assert!(!Prefix::default().is_hub_unit(&i.instance_unit(&instance)));
    }

    #[test]
    fn the_rules_of_a_namespace() {
        for good in ["t", "h1", "hostile", "a1b2c3d4", "x0"] {
            assert!(Prefix::new(Some(good)).is_ok(), "{good}");
        }
        for bad in [
            "",
            "1a",
            "A",
            "ab-c",
            "ab_c",
            "abcdefghi",
            "a.b",
            "ä",
            "a b",
            "-a",
            "a/b",
            "../x",
        ] {
            assert!(Prefix::new(Some(bad)).is_err(), "{bad:?}");
        }
        assert_eq!(Prefix::new(None).unwrap(), Prefix::default());
    }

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
    fn the_database_is_in_the_state_directory_when_there_is_one() {
        let l = Layout::default().with_state_dir("/var/lib/openseat-state");
        assert_eq!(l.database(), Path::new("/var/lib/openseat-state/hub.db"));
        // Nothing else moves.
        assert_eq!(
            l.layout_version_file(),
            Path::new("/var/lib/openseat/layout_version")
        );
        assert_eq!(l.data_dir(), Path::new("/var/lib/openseat"));
    }

    #[test]
    fn a_volume_lies_in_the_volumes_directory_of_its_kind() {
        let id = VolumeId::new();
        for (layout, root) in [
            (Layout::default(), "/var/lib/openseat/volumes"),
            (
                Layout::default().with_volumes_dir("/data/volumes"),
                "/data/volumes",
            ),
        ] {
            assert_eq!(layout.volumes_dir(), Path::new(root));
            for (path, below) in [
                (layout.process_volume(id), "process".to_owned()),
                (layout.systemd_volume(id), "systemd".to_owned()),
                (layout.podman_volume("c1", id), "podman/c1".to_owned()),
            ] {
                assert_eq!(path, PathBuf::from(format!("{root}/{below}/{id}")));
            }
            // Nothing else moves.
            assert_eq!(layout.data_dir(), Path::new("/var/lib/openseat"));
        }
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
        let cargo = Path::new("/var/lib/openseat/cache/cargo");
        let build = BuildId::new();
        assert_eq!(l.cargo_archives(), cargo.join("archives"));
        assert_eq!(
            l.cargo_incoming(build),
            cargo.join(format!("incoming/{build}"))
        );
        assert_eq!(l.cargo_crates(build), cargo.join(format!("crates/{build}")));
        assert_eq!(
            l.cargo_targets(space),
            cargo.join(format!("targets/{space}"))
        );
    }

    #[test]
    fn a_socket_path_fits_the_limit_of_a_unix_socket() {
        let id = InstanceId::new();
        let socket = Layout::default().instance_socket(&id);
        assert_eq!(socket, PathBuf::from(format!("/run/openseat/i/{id}/s")));
        assert!(socket.as_os_str().len() < 107);
        assert_eq!(
            Prefix::default().instance_unit(&id),
            format!("openseat-i-{id}.service")
        );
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
        assert_eq!(
            Prefix::default().run_unit(&id),
            format!("openseat-r-{id}.service")
        );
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
