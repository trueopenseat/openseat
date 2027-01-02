//! Validation of every request against the configuration, and the
//! operations themselves. Nothing unchecked reaches systemd or the disk.
//!
//! The request format is `openseat_types::helper_protocol`, shared with
//! the Hub. What the Hub claims is never taken on trust:
//!
//! *   Ids have their exact form, or the message is not read at all.
//! *   Every path that follows from an id is made here, from the helper's
//!     own configuration, with `openseat_types::paths::Layout`.
//! *   A path that must come from the request (bundle, working directory,
//!     lockfile, interpreter) must have exactly the form the layout gives
//!     it, and is then opened one part at a time without following a
//!     link, beneath a directory the helper trusts.
//! *   Limits are at or below `[limits]`. A build's limits come from
//!     `[builds]`.
//! *   The user of a unit is never in a request. It is the owner of the
//!     space's data directory or of the build's directory, which only the
//!     helper can set, and must lie inside `isolation.uid_range`.
//!
//! WHAT A TAKEN-OVER HUB CAN STILL DO, by design of the specification: run
//! code of its choosing inside a sandbox, as the user of any space. It
//! owns the bundles and the data directory, so it could do that anyway.
//!
//! systemd mounts a unit's directories by name, and the Hub's user owns
//! directories above them, so it could swap a checked directory for a
//! link between the check and the mount. That is closed inside the unit:
//! its first program, the helper's own, compares what was mounted with
//! the directories checked here and runs nothing where they differ (see
//! `mounted`). Log and environment files are passed as open descriptors
//! and never had the problem.

use crate::files::{self, FileError, Modes, Owner};
use crate::host::Accounts;
use crate::ids;
use crate::launch;
use crate::log::{Event, Log, Record};
use crate::mounted;
use crate::systemd::{Systemd, SystemdError, stop_with_grace};
use crate::unit::{self, BuildParams, Handles, Host, InstanceParams, RustUnit};
use crate::unit_elixir::ElixirUnit;
use crate::users;
use crate::volumes::{PodmanEntry, QuotaTools, VolumeLimits};
use openseat_types::config::HubConfig;
use openseat_types::helper_protocol::{
    BuildPhase, ELIXIR_PARTS, ENV_FILE_NAME, ElixirStart, HelperErrorCode, OLDEST_PROTOCOL_VERSION,
    Operation, Outcome, PROTOCOL_VERSION, Procedure, Reply, Request, Response, RustCache,
    RustPhase, ValidationContext, check_elixir_start, check_rust_start, elixir_part_missing,
    is_supported_version, toolchain_dir_refused,
};
use openseat_types::id::{BuildId, BundleId, InstanceId, SpaceId};
use openseat_types::paths::{BUILD_PROXY_SOCKET_NAME, Layout, Prefix, SOCKET_NAME};
use openseat_types::spec::{Limits, check_targets_beside, check_volume_mounts};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What the helper holds from its own configuration.
#[derive(Clone, Debug)]
pub struct Policy {
    pub layout: Layout,
    /// The directory of the runtime directories, `/run/openseat`.
    pub run_dir: PathBuf,
    /// The Hub's user: the only caller, and the owner of what is handed
    /// over.
    pub hub: Owner,
    /// First and last id the helper may give to spaces and builds.
    pub uid_range: (u32, u32),
    /// First and last group the helper may give to volumes
    /// (`isolation.volume_gids`). Without them there are no volumes.
    pub volume_gids: Option<(u32, u32)>,
    /// First and last project id the helper may give to volumes
    /// (`storage.project_ids`). Without them no quota is enforced.
    pub project_ids: Option<(u32, u32)>,
    /// The configuration's backends of kind `podman`.
    pub podman_backends: Vec<PodmanEntry>,
    /// Where the ids of their runtime users are read: `/etc/passwd` and
    /// `/etc/subgid`, except in tests.
    pub passwd: PathBuf,
    pub subgid: PathBuf,
    /// What project quotas are read and set with.
    pub quota_tools: QuotaTools,
    /// How long, and how much, work on a volume may take.
    pub volume_limits: VolumeLimits,
    pub interpreters: Vec<PathBuf>,
    pub max_limits: Limits,
    pub build_cpu: f64,
    pub build_memory: u64,
    pub build_timeout: Duration,
    /// The limits of a Rust build (`[builds.rust]`).
    pub rust: openseat_types::config::EffectiveRustBuilds,
    /// The Elixir toolchains the operator lists (`[[interpreters.elixir]]`).
    /// Not among `interpreters`: only an Elixir build is given one.
    pub elixir: Vec<openseat_types::config::ElixirInterpreter>,
    /// The limits of an Elixir build (`[builds.elixir]`).
    pub elixir_builds: openseat_types::config::ElixirBuildsConfig,
    pub uv: PathBuf,
    pub r_repository: Option<String>,
    pub r_platform: String,
    pub renv_version: String,
    /// The private Cargo registries (`repositories.cargo_registries`).
    pub cargo_registries: Vec<openseat_types::config::CargoRegistryConfig>,
    /// The directory from which the parents of a token file are checked:
    /// `/`, so that every one is. Only a test names another.
    pub token_dirs_from: PathBuf,
    /// The directories of the configured tools.
    pub tools: Vec<PathBuf>,
    /// The longest a run may be given.
    pub max_run_timeout: openseat_types::units::Duration,
    /// The largest output accepted.
    pub output_limits: crate::output::OutputLimits,
    pub host: Host,
    /// Where the accounts of unit users are written; see `users`.
    pub userdb: PathBuf,
    /// The Hub's key directory, which no unit may see. Only the probe
    /// uses it, as something to try to list.
    pub keys_dir: PathBuf,
    /// Where the processes of the host are listed: `/proc`, except in
    /// tests. A move is refused while any process runs as the space's
    /// user (C117), and an id is not chosen while a process holds it.
    pub proc_dir: PathBuf,
    /// Where the control groups are mounted: `/sys/fs/cgroup`, except in
    /// tests.
    pub cgroup_dir: PathBuf,
    /// Where systemd records the ids of its dynamic users:
    /// [`ids::DYNAMIC_UID_DIR`], except in tests.
    pub dynamic_uid_dir: PathBuf,
    /// The program that asks the name service whether an id has an
    /// account: [`ids::GETENT`], except in tests.
    pub getent: PathBuf,
    /// After how long a space that is still busy is answered with since
    /// when and what holds it (C121(5)): five minutes, except in tests.
    pub busy_report_after: Duration,
    /// How long a request waits for the lock on the accounts before it
    /// answers "busy" ([`users::ACCOUNTS_LOCK_WAIT`]; shorter in tests).
    pub accounts_lock_wait: Duration,
}

/// Refuses a configuration with a backend of kind `process`, the testing
/// backend. Its content runs as the Hub's own user with no sandbox, and
/// the helper trusts that user: such content could start units as any
/// space. The Hub refuses to start that backend where the helper's socket
/// is; this covers a socket the helper was given elsewhere (`--socket`).
pub fn refuse_testing_backend(config: &HubConfig) -> Result<(), String> {
    match config.backends.iter().find(|b| b.kind.testing_only()) {
        None => Ok(()),
        Some(testing) => Err(format!(
            "the configuration has the backend `{}` of kind `process`, the testing backend, \
             whose content runs as the Hub's own user with no sandbox; the helper trusts that \
             user and does not serve beside it. Use a backend of kind `systemd`, or run the \
             testing backend on a machine without the helper",
            testing.name
        )),
    }
}

impl Policy {
    /// Makes the policy from the configuration and the host's accounts.
    /// Refuses, with a message for the operator, a configuration with the
    /// testing backend ([`refuse_testing_backend`]), a Hub user that is
    /// missing or is root, and an id range that includes id 0, the Hub's
    /// user, or an id of an existing account or group.
    pub fn from_config(
        config: &HubConfig,
        run_dir: &Path,
        accounts: &Accounts,
        hub_user: &str,
        host: Host,
    ) -> Result<Self, String> {
        refuse_testing_backend(config)?;
        let prefix = config.isolation.prefix();
        if host.prefix != prefix {
            return Err(format!(
                "the helper was given the prefix `{}` and the configuration's \
                 `isolation.namespace` makes it `{}`",
                host.prefix.name(),
                prefix.name()
            ));
        }
        let Some((uid, gid)) = accounts.user(hub_user) else {
            return Err(format!(
                "there is no user `{hub_user}` in /etc/passwd; install the package's \
                 `openseat.sysusers` file and run `systemd-sysusers`"
            ));
        };
        if uid == 0 {
            return Err(format!(
                "the Hub's user `{hub_user}` is root; the Hub must run as an unprivileged user"
            ));
        }
        let [first, last] = config.isolation.uid_range;
        let key = "`isolation.uid_range`";
        if first > last {
            return Err(format!("{key}: the first id is above the last"));
        }
        if first == 0 {
            return Err(format!("{key} includes id 0, which is root"));
        }
        let inside = |id: u32| (first..=last).contains(&id);
        if inside(uid) || inside(gid) {
            return Err(format!("{key} includes the Hub's own user or group"));
        }
        if let Some((name, id, _)) = accounts.users.iter().find(|(_, id, _)| inside(*id)) {
            return Err(format!(
                "{key} includes id {id}, which is the account `{name}`; choose a range no \
                 account uses"
            ));
        }
        if let Some((name, id)) = accounts.groups.iter().find(|(_, id)| inside(*id)) {
            return Err(format!(
                "{key} includes id {id}, which is the group `{name}`; choose a range no \
                 group uses"
            ));
        }
        let interpreters = config
            .interpreters
            .python
            .iter()
            .chain(&config.interpreters.r)
            .chain(&config.interpreters.rust)
            .map(|i| i.path.clone())
            .collect();
        Ok(Self {
            layout: Layout::new(&config.server.data_dir, run_dir)
                .with_prefix(prefix)
                .with_volumes_dir(config.volumes_dir()),
            run_dir: run_dir.to_path_buf(),
            hub: Owner { uid, gid },
            uid_range: (first, last),
            volume_gids: config.isolation.volume_gids.map(|[a, b]| (a, b)),
            project_ids: config.storage.project_ids.map(|[a, b]| (a, b)),
            podman_backends: config
                .backends
                .iter()
                .filter_map(|b| {
                    let podman = b.podman_settings()?;
                    let volume_gids = podman.volume_group_ids().ok();
                    Some(PodmanEntry {
                        name: b.name.clone(),
                        runtime_user: podman.runtime_user,
                        other_ids: [podman.space_uids, podman.build_uids],
                        volume_gids,
                    })
                })
                .collect(),
            passwd: "/etc/passwd".into(),
            subgid: "/etc/subgid".into(),
            quota_tools: QuotaTools::default(),
            volume_limits: VolumeLimits::default(),
            interpreters,
            max_limits: Limits {
                cpu: config.limits.cpu,
                memory: config.limits.memory,
                pids: config.limits.pids,
            },
            build_cpu: config.builds.cpu,
            build_memory: config.builds.memory.as_bytes(),
            build_timeout: config.builds.timeout.as_std(),
            rust: config.builds.rust.effective(&config.builds),
            elixir: config.interpreters.elixir.clone(),
            elixir_builds: config.builds.elixir.clone(),
            uv: config.tools.uv.clone(),
            r_repository: config.repositories.r.clone(),
            r_platform: config.repositories.r_platform.clone(),
            renv_version: config.tools.renv_version.clone(),
            cargo_registries: config.repositories.cargo_registries.clone(),
            token_dirs_from: PathBuf::from("/"),
            tools: config
                .tools
                .installed
                .iter()
                .map(|t| t.path.clone())
                .collect(),
            max_run_timeout: config.limits.run_timeout,
            output_limits: crate::output::OutputLimits {
                files: u64::from(config.limits.output_files),
                bytes: config.limits.output_size.as_bytes(),
            },
            host,
            userdb: users::default_dir(),
            keys_dir: config.server.keys_dir.clone(),
            proc_dir: PathBuf::from("/proc"),
            cgroup_dir: PathBuf::from("/sys/fs/cgroup"),
            dynamic_uid_dir: PathBuf::from(ids::DYNAMIC_UID_DIR),
            getent: PathBuf::from(ids::GETENT),
            busy_report_after: BUSY_REPORT_AFTER,
            accounts_lock_wait: users::ACCOUNTS_LOCK_WAIT,
        })
    }

    pub(crate) fn in_range(&self, id: u32) -> bool {
        id != 0 && (self.uid_range.0..=self.uid_range.1).contains(&id)
    }

    /// Whether `gid` is one the helper may have given to a volume.
    pub(crate) fn is_volume_gid(&self, gid: u32) -> bool {
        gid != 0
            && self
                .volume_gids
                .is_some_and(|(first, last)| (first..=last).contains(&gid))
    }

    /// The processes of the host, as [`ids::Processes`] reads them.
    pub(crate) fn processes(&self) -> Result<ids::Processes, String> {
        let parent = rustix::process::getppid().map(|pid| pid.as_raw_nonzero().get() as u32);
        ids::Processes::read(&self.proc_dir, parent)
    }

    /// Whether `project` is one the helper may have given to a volume.
    pub(crate) fn is_volume_project(&self, project: u32) -> bool {
        project != 0
            && self
                .project_ids
                .is_some_and(|(first, last)| (first..=last).contains(&project))
    }

    /// The directories no volume may be mounted at, in or around: the Hub's
    /// own, and those of the programs a unit is shown.
    fn own_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = vec![
            self.layout.data_dir().to_path_buf(),
            self.layout.run_dir().to_path_buf(),
            self.layout.volumes_dir(),
            self.host.launcher.clone(),
        ];
        dirs.extend(
            self.interpreters
                .iter()
                .map(|path| unit::interpreter_root(path).unwrap_or_else(|| path.clone())),
        );
        dirs.extend(self.tools.iter().map(|path| {
            openseat_types::config::tool_root(path)
                // As `unit::run` shows them.
                .filter(|root| root.components().count() > 2)
                .unwrap_or_else(|| path.clone())
        }));
        dirs
    }

    pub(crate) fn validation(&self) -> ValidationContext {
        ValidationContext {
            layout: self.layout.clone(),
            interpreters: self.interpreters.clone(),
            max_limits: self.max_limits.clone(),
            tools: self.tools.clone(),
            max_run_timeout: self.max_run_timeout,
            output_size: openseat_types::units::ByteSize::from_bytes(self.output_limits.bytes),
            output_files: self.output_limits.files,
        }
    }
}

/// The answer, `busy`, while an operation of a move works on the space.
const MOVE_WORKS: &str = "an operation of a move works on this space's data; ask again when it \
                          is done";

/// After how long a busy space is answered with since when it is busy.
pub const BUSY_REPORT_AFTER: Duration = Duration::from_secs(5 * 60);

/// The root-owned file in `spaces/<id>` that holds every start of the space
/// back: systemd gave the space's id to a dynamic user while the helper's
/// accounts were not there (C121(1)). Written when the accounts are
/// restored; only an operator removes it (docs/troubleshooting.md).
pub const HELD: &str = "held";

/// The answer while what a move left is there: a neutral form in
/// `moving`, or a take whose walk has not ended (J9).
const MOVE_UNFINISHED: &str = "a move of this space is not finished: its data is in `moving`, or \
                               a take of it has not ended; repeat the hand-over or the take, or \
                               remove the space";

/// The root-owned file in `spaces/<id>` that says a take of the space has
/// renamed its data in and not yet given all of it: from right before the
/// rename until the take's walk ends (J9).
const TAKING: &str = "taking";

/// Why a request was not done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub code: HelperErrorCode,
    pub message: String,
}

impl Refusal {
    pub(crate) fn new(code: HelperErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::new(HelperErrorCode::Invalid, message)
    }

    pub(crate) fn refused(message: impl Into<String>) -> Self {
        Self::new(HelperErrorCode::Refused, message)
    }

    pub(crate) fn failed(message: impl Into<String>) -> Self {
        Self::new(HelperErrorCode::Failed, message)
    }
}

impl From<FileError> for Refusal {
    fn from(error: FileError) -> Self {
        match error {
            FileError::NotFound(m) => Self::new(HelperErrorCode::NotFound, m),
            FileError::Refused(m) => Self::refused(m),
            FileError::Failed(m) => Self::failed(m),
        }
    }
}

impl From<SystemdError> for Refusal {
    fn from(error: SystemdError) -> Self {
        match error {
            SystemdError::NotFound(m) => Self::new(HelperErrorCode::NotFound, m),
            SystemdError::Failed(m) => Self::failed(m),
        }
    }
}

pub(crate) type Done<T> = Result<T, Refusal>;

/// Who sent a request, as the socket says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Caller {
    pub uid: Option<u32>,
    pub pid: Option<i32>,
}

/// The helper's lock, held until dropped; see [`Helper::lock`].
pub(crate) struct Locked<'a> {
    _guard: std::sync::MutexGuard<'a, ()>,
}

/// The helper: its policy, systemd, and its log.
pub struct Helper {
    pub(crate) policy: Policy,
    pub(crate) systemd: Box<dyn Systemd>,
    pub(crate) log: Log,
    /// Held while directories are created, handed over or removed and
    /// while a user id is chosen, so that two requests cannot choose the
    /// same id.
    files: Mutex<()>,
    /// How often a unit is looked at while it is being stopped.
    poll: Duration,
    /// The checked directories of builds that may still run, by unit.
    held: Mutex<HashMap<String, Held>>,
    /// The runs a request is working on: started, finished or removed.
    /// A second request for the same run is refused meanwhile, so the
    /// long walks of a run's own directories need no other lock.
    pub(crate) busy_runs: Mutex<HashSet<openseat_types::id::RunId>>,
    /// The units of instances and runs a request is starting now.
    starting_units: Mutex<HashSet<String>>,
    /// The builds and resolutions a request works on. Another request about
    /// the same one waits: see [`Helper::working_on`].
    builds: Mutex<HashSet<BuildId>>,
    /// Told when one of them is free again.
    build_free: std::sync::Condvar,
    /// The spaces a move or a start is working on. The operations of a
    /// move are serialised per space by it, and a unit of a space is not
    /// started while its data moves; see [`Helper::moving`] and
    /// [`Helper::starting`].
    spaces: Mutex<HashMap<SpaceId, SpaceUse>>,
    /// What tests run at a step of a move; see [`Helper::on_move_step`].
    move_hook: Mutex<Option<MoveHook>>,
    /// Since when a space's user has been held only by units that are
    /// stopping (busy), by id; see [`Helper::refuse_while_in_use`].
    settling_since: Mutex<HashMap<u32, std::time::SystemTime>>,
    /// Set by a test: the no-replace rename answers "invalid", as on a
    /// file system that does not have it; see
    /// [`Helper::without_noreplace_rename`].
    no_noreplace: std::sync::atomic::AtomicBool,
    /// What arms a deadline's timer: the service manager's, unless a test
    /// puts another.
    timers: Box<dyn crate::deadline::TimerHost>,
    /// What requests about volumes hold while they work.
    pub(crate) volume_work: crate::volumes::Work,
}

type MoveHook = Arc<dyn Fn(MoveStep, &Helper) + Send + Sync>;

/// A step of a move at which a test can act as a hostile Hub would.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveStep {
    /// `take_space`, under the lock, right before the neutral form is
    /// renamed into the space's directory.
    BeforeTakeRename,
    /// `hand_over_space`, right after the top of the neutral form became
    /// the Hub's user's: the moment the space's id is free.
    HandOverIdFreed,
    /// `prepare_build`, while the files of the build are given to its user.
    BuildGiven,
}

/// What requests are working on one space.
#[derive(Clone, Copy, Debug, Default)]
struct SpaceUse {
    /// An operation of a move.
    moving: bool,
    /// Since when the operation of a move works on the space.
    since: Option<std::time::SystemTime>,
    /// Starts of the space's units under way.
    starting: u32,
}

/// A unit a request is starting, until dropped.
pub(crate) struct UnitTaken<'a>(&'a Mutex<HashSet<String>>, String);

impl Drop for UnitTaken<'_> {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.1);
    }
}

/// A build a request works on, until dropped.
struct BuildTaken<'a>(&'a Helper, BuildId);

impl Drop for BuildTaken<'_> {
    fn drop(&mut self) {
        let mut builds = self.0.builds.lock().unwrap_or_else(|e| e.into_inner());
        builds.remove(&self.1);
        self.0.build_free.notify_all();
    }
}

/// A space taken by an operation of a move, or by a start of one of its
/// units, until it is dropped.
pub(crate) struct SpaceTaken<'a> {
    helper: &'a Helper,
    space: SpaceId,
    moving: bool,
}

impl Drop for SpaceTaken<'_> {
    fn drop(&mut self) {
        let mut spaces = self.helper.spaces();
        if let Some(entry) = spaces.get_mut(&self.space) {
            if self.moving {
                entry.moving = false;
                entry.since = None;
            } else {
                entry.starting = entry.starting.saturating_sub(1);
            }
            if !entry.moving && entry.starting == 0 {
                spaces.remove(&self.space);
            }
        }
    }
}

/// The directories of one unit, kept open. See `Helper::hold`.
struct Held {
    /// Whether systemd was asked for the unit and accepted.
    started: bool,
    _directories: Vec<OwnedFd>,
}

/// The form of a 64-character environment key.
fn key_component(key: &str) -> &OsStr {
    OsStr::new(key)
}

fn subject(prefix: &Prefix, operation: &Operation) -> Option<String> {
    Some(match operation {
        Operation::StartInstance { instance_id, .. } => prefix.instance_unit(instance_id),
        Operation::StartBuild { build_id, .. }
        | Operation::StartResolve {
            resolve_id: build_id,
            ..
        }
        | Operation::PrepareBuild { build_id, .. }
        | Operation::RemoveBuild { build_id, .. }
        | Operation::FinishBuild { build_id, .. }
        | Operation::CollectCrates { build_id }
        | Operation::TakeTarget { build_id, .. }
        | Operation::KeepTarget { build_id, .. } => prefix.build_unit(*build_id),
        // Only a name of the right form is worth a line; anything else is
        // shortened so that a caller cannot write what it likes to the log.
        Operation::Stop { unit, .. } | Operation::UnitStatus { unit } => {
            if prefix.is_hub_unit(unit) {
                unit.clone()
            } else {
                format!("(not a unit of the Hub, {} bytes)", unit.len())
            }
        }
        Operation::PrepareSpace { space_id }
        | Operation::RemoveSpace { space_id }
        | Operation::SpaceDataEmpty { space_id }
        | Operation::HandOverSpace { space_id }
        | Operation::TakeSpace { space_id } => format!("space {space_id}"),
        Operation::VolumeCreate { volume_id, .. }
        | Operation::VolumeResize { volume_id, .. }
        | Operation::VolumeMeasure { volume_id }
        | Operation::VolumeRemove { volume_id }
        | Operation::VolumeQuota { volume_id, .. } => format!("volume {volume_id}"),
        Operation::StartRun { instance_id, .. }
        | Operation::RunStatus { instance_id, .. }
        | Operation::FinishRun { instance_id, .. }
        | Operation::RemoveRun { instance_id, .. } => prefix.run_unit(instance_id),
        Operation::ProbeShared { scratch } => format!("trial {scratch}"),
        Operation::SetDeadline { unit, .. } => {
            if prefix.is_hub_unit(unit) {
                unit.clone()
            } else {
                format!("(not a unit of the Hub, {} bytes)", unit.len())
            }
        }
        Operation::List | Operation::Probe {} => return None,
    })
}

/// The build or the resolution an operation is about.
fn build_of(operation: &Operation) -> Option<BuildId> {
    match operation {
        Operation::StartBuild { build_id, .. }
        | Operation::StartResolve {
            resolve_id: build_id,
            ..
        }
        | Operation::PrepareBuild { build_id, .. }
        | Operation::RemoveBuild { build_id, .. }
        | Operation::FinishBuild { build_id, .. }
        | Operation::CollectCrates { build_id }
        | Operation::TakeTarget { build_id, .. }
        | Operation::KeepTarget { build_id, .. } => Some(*build_id),
        _ => None,
    }
}

/// Whether the operation names a Hub socket directory (version 2).
fn names_hub_socket(operation: &Operation) -> bool {
    matches!(
        operation,
        Operation::StartInstance {
            hub_socket_dir: Some(_),
            ..
        } | Operation::StartRun {
            hub_socket_dir: Some(_),
            ..
        }
    )
}

/// A number from text, for spreading ids over the range. Not a secret and
/// not a security measure.
fn spread(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

impl Helper {
    pub fn new(policy: Policy, systemd: Box<dyn Systemd>, log: Log) -> Self {
        Self {
            policy,
            systemd,
            log,
            files: Mutex::new(()),
            poll: Duration::from_millis(100),
            held: Mutex::new(HashMap::new()),
            busy_runs: Mutex::new(HashSet::new()),
            starting_units: Mutex::new(HashSet::new()),
            builds: Mutex::new(HashSet::new()),
            build_free: std::sync::Condvar::new(),
            spaces: Mutex::new(HashMap::new()),
            move_hook: Mutex::new(None),
            settling_since: Mutex::new(HashMap::new()),
            no_noreplace: std::sync::atomic::AtomicBool::new(false),
            timers: Box::new(crate::deadline::SystemdTimers),
            volume_work: crate::volumes::Work::default(),
        }
    }

    /// Arms deadlines with `timers`: for tests that have no service
    /// manager.
    #[doc(hidden)]
    #[must_use]
    pub fn with_timers(mut self, timers: Box<dyn crate::deadline::TimerHost>) -> Self {
        self.timers = timers;
        self
    }

    /// From now on the no-replace rename answers "invalid" to this
    /// helper, as on NFS or GlusterFS: for tests of putting in place
    /// without it (C70).
    #[doc(hidden)]
    pub fn without_noreplace_rename(&self) {
        self.no_noreplace
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// [`files::place_new`], for a tree or a file of the data directory.
    pub(crate) fn place_new(
        &self,
        from: impl AsFd,
        name: &OsStr,
        to: impl AsFd,
        to_name: &OsStr,
    ) -> files::Result<()> {
        if self.no_noreplace.load(std::sync::atomic::Ordering::SeqCst) {
            files::place_new_with(&files::rename_noreplace_unknown, from, name, to, to_name)
        } else {
            files::place_new(from, name, to, to_name)
        }
    }

    /// Runs `hook` at each [`MoveStep`]: for tests, which act there as a
    /// hostile Hub would.
    #[doc(hidden)]
    pub fn on_move_step(&self, hook: impl Fn(MoveStep, &Helper) + Send + Sync + 'static) {
        *self.move_hook.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(hook));
    }

    fn move_step(&self, step: MoveStep) {
        let hook = self
            .move_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook(step, self);
        }
    }

    /// Whether the lock of the helper's files is held now: for tests,
    /// from a [`MoveStep`].
    #[doc(hidden)]
    pub fn files_locked(&self) -> bool {
        self.files.try_lock().is_err()
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    pub fn log(&self) -> &Log {
        &self.log
    }

    /// Does one request and writes one record about it.
    pub fn handle(&self, request: &Request, caller: Caller) -> Response {
        self.handle_until(request, caller, &|| false)
    }

    /// As [`Helper::handle`]; a move's walk asks `stop` before each entry
    /// and ends there when it says true: the caller is gone (C117(4)).
    pub fn handle_until(
        &self,
        request: &Request,
        caller: Caller,
        stop: &dyn Fn() -> bool,
    ) -> Response {
        let operation = &request.operation;
        // A request of an earlier version is answered in that version, as
        // before; it cannot name what a later version added.
        let result = if !is_supported_version(request.version) {
            Err(Refusal::new(
                HelperErrorCode::UnsupportedVersion,
                format!(
                    "the request is of protocol version {}, the helper speaks \
                     {OLDEST_PROTOCOL_VERSION} to {PROTOCOL_VERSION}; install the same release \
                     of the Hub and the helper",
                    request.version
                ),
            ))
        } else if request.version < 2 && names_hub_socket(operation) {
            Err(Refusal::invalid(
                "a request of protocol version 1 cannot name a Hub socket directory",
            ))
        } else if request.version < operation.introduced_in() {
            Err(Refusal::invalid(format!(
                "`{}` is of protocol version {}; the request names version {}",
                operation.name(),
                operation.introduced_in(),
                request.version
            )))
        } else {
            self.perform(operation, caller, stop)
        };
        // Busy is an answer of version 4; an earlier request is never
        // given it. The Hub of version 4 sends every request that can be
        // answered busy in version 4 (C121(5)).
        let result = result.map_err(|mut refusal| {
            if refusal.code == HelperErrorCode::Busy
                && request.version < openseat_types::helper_protocol::MOVE_PROTOCOL_VERSION
            {
                refusal.code = HelperErrorCode::Refused;
            }
            refusal
        });
        let (event, message) = match &result {
            Ok(_) => (Event::Done, String::new()),
            Err(refusal) if refusal.code == HelperErrorCode::Failed => {
                (Event::Failed, refusal.message.clone())
            }
            Err(refusal) => (Event::Refused, refusal.message.clone()),
        };
        self.log.write(&Record {
            event,
            peer_uid: caller.uid,
            peer_pid: caller.pid,
            request: Some(request.id),
            operation: Some(operation.name()),
            subject: subject(self.policy.layout.prefix(), operation),
            message,
        });
        Response {
            version: if is_supported_version(request.version) {
                request.version
            } else {
                PROTOCOL_VERSION
            },
            id: request.id,
            outcome: match result {
                Ok(reply) => Outcome::Ok { reply },
                Err(Refusal { code, message }) => Outcome::Error { code, message },
            },
        }
    }

    fn perform(
        &self,
        operation: &Operation,
        caller: Caller,
        stop: &dyn Fn() -> bool,
    ) -> Done<Reply> {
        if let Operation::StartInstance { volumes, .. } | Operation::StartRun { volumes, .. } =
            operation
        {
            // First, for their own codes; `validate` has only `invalid`.
            check_volume_mounts(volumes)?;
            check_targets_beside(volumes, &self.policy.own_dirs())?;
        }
        operation
            .validate(&self.policy.validation())
            .map_err(Refusal::invalid)?;
        let _build = build_of(operation).map(|build| self.working_on(build));
        match operation {
            Operation::StartInstance { .. } => self.start_instance(operation),
            Operation::StartBuild { .. } => self.start_build(operation),
            Operation::StartResolve { .. } => self.start_resolve(operation),
            Operation::Stop { unit, grace_ms } => self.stop(unit, *grace_ms),
            Operation::List => {
                let units = self
                    .systemd
                    .list()?
                    .into_iter()
                    .map(|record| record.info)
                    .filter(|info| self.policy.layout.prefix().is_hub_unit(&info.unit))
                    .collect();
                Ok(Reply::Units { units })
            }
            Operation::UnitStatus { unit } => match self.systemd.status(unit)? {
                Some(record) => Ok(Reply::Unit { unit: record.info }),
                None => Err(Refusal::new(
                    HelperErrorCode::NotFound,
                    format!("there is no unit `{unit}`"),
                )),
            },
            Operation::PrepareSpace { space_id } => self.prepare_space(*space_id),
            Operation::RemoveSpace { space_id } => self.remove_space(*space_id),
            Operation::PrepareBuild {
                build_id,
                environment_key,
            } => self.prepare_build(*build_id, environment_key),
            Operation::RemoveBuild {
                build_id,
                environment_key,
            } => self.remove_build(*build_id, environment_key),
            Operation::FinishBuild {
                build_id,
                environment_key,
            } => self.finish_build(*build_id, environment_key),
            Operation::Probe {} => self.probe(caller),
            Operation::StartRun { .. } => self.start_run(operation),
            Operation::RunStatus {
                run_id,
                instance_id,
            } => Ok(Reply::Run {
                status: self.run_status(*run_id, instance_id)?,
            }),
            Operation::FinishRun {
                run_id,
                instance_id,
                keep_output,
            } => self.finish_run(*run_id, instance_id, *keep_output),
            Operation::RemoveRun {
                run_id,
                instance_id,
            } => self.remove_run(*run_id, instance_id),
            Operation::SpaceDataEmpty { space_id } => self.space_data_empty(*space_id),
            Operation::HandOverSpace { space_id } => self.hand_over_space(*space_id, stop),
            Operation::TakeSpace { space_id } => self.take_space(*space_id, stop),
            Operation::ProbeShared { scratch } => self.probe_shared(scratch),
            Operation::SetDeadline {
                unit,
                deadline_ms,
                grace_ms,
            } => self.set_deadline(unit, *deadline_ms, *grace_ms),
            Operation::VolumeCreate {
                volume_id,
                quota_bytes,
                hard,
            } => {
                let made = self.volumes()?.create(*volume_id, *quota_bytes, *hard)?;
                Ok(Reply::Volume {
                    gid: made.gid,
                    project_id: made.project_id,
                })
            }
            Operation::VolumeResize {
                volume_id,
                quota_bytes,
            } => {
                self.volumes()?.resize(*volume_id, *quota_bytes)?;
                Ok(Reply::Done)
            }
            Operation::VolumeMeasure { volume_id } => {
                let measured = self.volumes()?.measure(*volume_id, stop)?;
                Ok(Reply::VolumeSize {
                    bytes: measured.bytes,
                    files: measured.files,
                    unshared: measured.unshared,
                    unshared_paths: measured.unshared_paths,
                })
            }
            Operation::VolumeRemove { volume_id } => Ok(Reply::Removed {
                removed: self.volumes()?.remove(*volume_id, stop)?,
            }),
            Operation::VolumeQuota {
                backend,
                volume_id,
                quota_bytes,
            } => {
                self.volumes()?
                    .quota_of(backend, *volume_id, *quota_bytes)?;
                Ok(Reply::Done)
            }
            Operation::CollectCrates { build_id } => self.collect_crates(*build_id),
            Operation::TakeTarget {
                build_id,
                space_id,
                slot,
            } => self.take_target(*build_id, *space_id, slot),
            Operation::KeepTarget {
                build_id,
                space_id,
                slot,
            } => self.keep_target(*build_id, *space_id, slot),
        }
    }

    /// Arms the moving deadline of a unit of the Hub (C91). The time is
    /// on the clock that goes on in a suspension. This process reads
    /// that clock itself. A deadline further ahead than the grace is
    /// refused. The timer is armed by [`crate::deadline::arm_deadline`].
    fn set_deadline(&self, unit: &str, deadline_ms: u64, grace_ms: u64) -> Done<Reply> {
        let now_ms = u64::try_from(crate::deadline::boot_now().as_millis()).unwrap_or(u64::MAX);
        let grace = Duration::from_millis(grace_ms);
        if !crate::deadline::within_grace(deadline_ms, now_ms, grace) {
            return Err(Refusal::invalid(
                "the deadline is further ahead than the grace",
            ));
        }
        // Only a unit of the Hub's own: an instance, a build or a run.
        let kind =
            crate::deadline::unit_kind(self.policy.layout.prefix(), unit).ok_or_else(|| {
                Refusal::invalid("a deadline is set on a run, build or instance unit of the Hub")
            })?;
        // A timer is bound to a unit that goes: for one that is not going
        // there is nothing to stop, and a timer made for it would be a
        // stray one. This is also how a Hub asks whether the helper can
        // arm at all: a helper that does, answers `not_found` for a unit
        // that was never there; an earlier helper does not know the
        // request.
        match self.systemd.status(unit)? {
            Some(record)
                if matches!(
                    record.info.state,
                    openseat_types::helper_protocol::UnitState::Active
                        | openseat_types::helper_protocol::UnitState::Activating
                ) && !record.settling => {}
            _ => {
                return Err(Refusal::new(
                    HelperErrorCode::NotFound,
                    format!("`{unit}` is not going; there is nothing to set a deadline on"),
                ));
            }
        }
        let result_dir = match kind {
            crate::deadline::UnitKind::Run(instance) => Some(
                self.policy
                    .run_dir
                    .join(Self::run_relative(&instance))
                    .join(openseat_types::paths::RUN_RESULT_DIR_NAME),
            ),
            _ => None,
        };
        // The program the timer starts is this helper, as it is for the
        // run's own end: the launcher the units name.
        let helper = self.policy.host.launcher.to_str().ok_or_else(|| {
            Refusal::new(
                HelperErrorCode::Failed,
                "the helper's own path is not known",
            )
        })?;
        let program = crate::deadline::deadline_program(
            helper,
            self.policy.layout.prefix(),
            unit,
            result_dir.as_deref().and_then(|dir| dir.to_str()),
        );
        crate::deadline::arm_deadline(self.timers.as_ref(), unit, deadline_ms, program)
            .map_err(|error| arm_refusal(unit, error))?;
        Ok(Reply::Done)
    }

    /// The helper's lock: a mutex that serialises its own threads' work
    /// on the trees and units, walks of trees included. It does not hold
    /// the lock file on the accounts (C130(4)): that is taken only around
    /// a read or write of accounts ([`Self::lock_accounts`]), so a long
    /// step under this lock, such as the removal of a large space, does
    /// not make a start of another space answer "busy". A thread that
    /// waits for this mutex waits as long as its holder works.
    ///
    /// It does not fail; it gives [`Done`] so that its callers stay as
    /// they are.
    pub(crate) fn lock(&self) -> Done<Locked<'_>> {
        Ok(self.mutex())
    }

    /// Takes a build for one request, and waits while another one works on
    /// it. So a copy of crates or of a `target` directory, which takes long
    /// and holds no other lock, never meets a start of the build's unit or
    /// the removal of its directories. It is taken before every other lock,
    /// and nothing that holds another lock waits for it.
    fn working_on(&self, build: BuildId) -> BuildTaken<'_> {
        let mut builds = self.builds.lock().unwrap_or_else(|e| e.into_inner());
        while !builds.insert(build) {
            builds = self
                .build_free
                .wait(builds)
                .unwrap_or_else(|e| e.into_inner());
        }
        BuildTaken(self, build)
    }

    /// [`Self::lock`], for a clean-up that has no answer to give.
    pub(crate) fn mutex(&self) -> Locked<'_> {
        Locked {
            _guard: self.files.lock().unwrap_or_else(|e| e.into_inner()),
        }
    }

    /// The lock file on the accounts, shared with `restore-accounts` (the
    /// early unit), held while accounts are read or written and never
    /// through a walk or another long step (C130(4)); `what` says for
    /// what, in the note a waiting writer reads. Busy when another writer
    /// kept it for [`Policy::accounts_lock_wait`]. When it cannot be made
    /// or opened, the failure is logged and nothing is held, as before
    /// the lock existed.
    ///
    /// No thread waits on itself: nothing takes the file while it holds
    /// it, and nothing that holds it waits for the mutex. A thread that
    /// holds the mutex may wait here for at most that long.
    pub(crate) fn lock_accounts(&self, what: &str) -> Done<Option<users::AccountsLock>> {
        let holder = format!("openseat-helper (pid {}), {what}", std::process::id());
        match users::lock_accounts(&self.policy.userdb, self.policy.accounts_lock_wait, &holder) {
            Ok(lock) => Ok(Some(lock)),
            Err(e @ users::LockError::Held(..)) => Err(Refusal::new(
                HelperErrorCode::Busy,
                format!(
                    "the accounts in `{}` are locked: {e}; ask again",
                    self.policy.userdb.display()
                ),
            )),
            Err(e) => {
                self.log.write(&Record::new(
                    Event::Failed,
                    format!(
                        "the lock on the accounts in `{}` cannot be taken: {e}",
                        self.policy.userdb.display()
                    ),
                ));
                Ok(None)
            }
        }
    }

    pub(crate) fn data_root(&self) -> Done<OwnedFd> {
        Ok(files::open_root(self.policy.layout.data_dir())?)
    }

    pub(crate) fn null() -> Done<std::fs::File> {
        std::fs::File::open("/dev/null")
            .map_err(|e| Refusal::failed(format!("cannot open /dev/null: {e}")))
    }

    /// The user a directory was given to by the helper: its owner, which
    /// must lie in the id range and have the group of the same number.
    pub(crate) fn user_of(&self, dir: impl AsFd, what: &str) -> Done<Owner> {
        let stat = files::stat_fd(dir)?;
        if !self.policy.in_range(stat.st_uid) || stat.st_gid != stat.st_uid {
            return Err(Refusal::refused(format!(
                "{what} does not belong to a user of `isolation.uid_range`; it was not \
                 prepared by the helper"
            )));
        }
        Ok(Owner {
            uid: stat.st_uid,
            gid: stat.st_gid,
        })
    }

    /// Fails unless the directory belongs to the Hub's user.
    pub(crate) fn hub_owned(&self, dir: impl AsFd, what: &str) -> Done<()> {
        if files::stat_fd(dir)?.st_uid != self.policy.hub.uid {
            return Err(Refusal::refused(format!(
                "{what} does not belong to the Hub's user"
            )));
        }
        Ok(())
    }

    /// The directory of a unit's Hub socket, if the request names one:
    /// `h/<instance id>` of the runtime directory, the Hub's user's, with
    /// the Hub's socket in it. It is given to the space's group, mode 0750
    /// (`files::share_hub_socket_dir`), and stays open until the unit is
    /// set up, so that what systemd binds is checked to be this directory.
    pub(crate) fn hub_socket(
        &self,
        run_root: &OwnedFd,
        instance: &InstanceId,
        wanted: bool,
        user: Owner,
    ) -> Done<Option<OwnedFd>> {
        if !wanted {
            return Ok(None);
        }
        let dir = files::open_beneath(run_root, &Path::new("h").join(instance.as_str())).map_err(
            |e| match e {
                FileError::NotFound(_) => Refusal::refused(
                    "the unit's Hub socket directory is missing; the Hub makes it before it \
                     asks for the unit",
                ),
                e => e.into(),
            },
        )?;
        self.hub_owned(&dir, "the unit's Hub socket directory")?;
        files::share_hub_socket_dir(
            &dir,
            OsStr::new(openseat_types::paths::HUB_SOCKET_NAME),
            self.policy.hub,
            user.gid,
        )?;
        Ok(Some(dir))
    }

    /// systemd starts a unit only as a user that has an account. Takes
    /// the lock file on the accounts while it writes (C128(11)).
    pub(crate) fn account(&self, user: Owner) -> Done<()> {
        let _accounts = self.lock_accounts(&format!("writing the account of id {}", user.uid))?;
        users::ensure_account(&self.policy.userdb, self.policy.layout.prefix(), user.uid)
            .map_err(Refusal::failed)
    }

    /// Removes the account of `uid`, under the lock file on the accounts.
    pub(crate) fn remove_account(&self, uid: u32) -> Done<()> {
        let _accounts = self.lock_accounts(&format!("removing the account of id {uid}"))?;
        users::remove_account(&self.policy.userdb, self.policy.layout.prefix(), uid);
        Ok(())
    }

    /// [`Self::remove_account`] for a step that has no answer to give
    /// "busy" in: when the lock file stays held, that is logged and the
    /// account is removed all the same.
    pub(crate) fn remove_account_even_if_busy(&self, uid: u32) {
        let _accounts = self
            .lock_accounts(&format!("removing the account of id {uid}"))
            .unwrap_or_else(|refusal| {
                self.log.write(&Record::new(Event::Failed, refusal.message));
                None
            });
        users::remove_account(&self.policy.userdb, self.policy.layout.prefix(), uid);
    }

    pub(crate) fn open_log(&self, data: &OwnedFd, directory: &str, name: String) -> Done<OwnedFd> {
        let logs = files::open_beneath(data, Path::new(directory)).map_err(|e| match e {
            FileError::NotFound(_) => Refusal::failed(format!(
                "the log directory `{directory}` is missing from the data directory; \
                 install the package's `openseat.tmpfiles` file"
            )),
            e => e.into(),
        })?;
        Ok(files::open_log(&logs, OsStr::new(&name), self.policy.hub)?)
    }

    fn start_instance(&self, operation: &Operation) -> Done<Reply> {
        let Operation::StartInstance {
            instance_id,
            space_id,
            bundle_path,
            env_path,
            interpreter_path,
            command,
            workdir,
            limits,
            network,
            env_file: _,
            hub_socket_dir,
            volumes,
        } = operation
        else {
            unreachable!("called for `start_instance` only");
        };
        // Held until the unit is started: a move of the space waits for
        // it, and sees the unit.
        let _starting = self.starting(*space_id)?;
        let name = self.policy.layout.prefix().instance_unit(instance_id);
        let _alone = self.starting_unit(&name)?;
        let policy = &self.policy;
        let layout = &policy.layout;
        let data = self.data_root()?;

        // The bundle: exactly `bundles/<space>/<bundle id>`.
        let bundles = PathBuf::from("bundles").join(space_id.to_string());
        let bundle_name = bundle_path
            .strip_prefix(layout.data_dir().join(&bundles))
            .ok()
            .and_then(|rest| rest.to_str())
            .filter(|name| name.parse::<BundleId>().is_ok())
            .ok_or_else(|| Refusal::invalid("the bundle path does not end in a bundle id"))?;
        let bundle = files::open_beneath(&data, &bundles.join(bundle_name))?;
        self.hub_owned(&bundle, "the bundle")?;
        // `validate` has shown that the working directory lies in the
        // bundle; here, that it is a real directory with no link on the way.
        let inside = workdir
            .strip_prefix(bundle_path)
            .map_err(|_| Refusal::invalid("the working directory is not inside the bundle"))?;
        files::open_beneath(&bundle, inside)?;

        // The environment: finished, so it belongs to the Hub's user.
        let key = env_path
            .file_name()
            .ok_or_else(|| Refusal::invalid("the environment path has no key"))?;
        let environment = files::open_beneath(&data, &Path::new("envs").join(key))?;
        self.hub_owned(&environment, "the environment")
            .map_err(|_| {
                Refusal::refused(
                    "the environment does not belong to the Hub's user: it is not finished",
                )
            })?;

        // The space's user is the owner of its data directory.
        let space_data = Path::new("spaces").join(space_id.to_string()).join("data");
        let space = files::open_beneath(&data, &space_data).map_err(|e| match e {
            FileError::NotFound(_) => {
                Refusal::refused("the space has no data directory; ask for `prepare_space` first")
            }
            e => e.into(),
        })?;
        let user = self.user_of(&space, "the space's data directory")?;
        self.account(user)?;
        // Taken until this returns: the unit's process exists by then.
        let volumes = self.volumes_of_start(user, volumes)?;

        // The runtime directory and the environment file in it.
        let run_root = files::open_root(&policy.run_dir)?;
        let run_relative = Path::new("i").join(instance_id.as_str());
        let run = files::open_beneath(&run_root, &run_relative)?;
        self.hub_owned(&run, "the instance's runtime directory")?;
        let (env_file, content) = files::read_owned_file(
            &run,
            OsStr::new(ENV_FILE_NAME),
            policy.hub.uid,
            launch::MAX_ENVIRONMENT,
        )?;
        launch::parse_environment(&content).map_err(Refusal::invalid)?;

        let log = self.open_log(&data, "logs/instances", format!("{instance_id}.log"))?;
        files::share_socket_dir(&run, policy.hub, user.gid)?;
        let hub_socket = self.hub_socket(&run_root, instance_id, hub_socket_dir.is_some(), user)?;
        let hub_socket_path = layout.hub_socket_dir(instance_id);

        let run_dir = layout.instance_run_dir(instance_id);
        let data_dir = layout.space_data(*space_id);
        // An instance with network access gets a network namespace of its
        // own first. One that is still known to systemd keeps the network
        // it has: it must be stopped before it is started again.
        let with_network = *network == openseat_types::settings::Network::Allow;
        if (with_network || !volumes.is_empty()) && self.systemd.status(&name)?.is_some() {
            return Err(Refusal::refused(format!(
                "the unit `{name}` exists already; stop it first"
            )));
        }
        let unit_volumes = volumes
            .iter()
            .map(|volume| volume.as_unit())
            .collect::<Done<Vec<_>>>()?;
        if with_network {
            self.network_up(&name)?;
        }
        let unit = unit::instance(
            &policy.host,
            &InstanceParams {
                instance_id,
                user,
                // The directories as they are now, open here until the
                // unit's first program runs: what systemd mounts by these
                // names is compared with them inside the unit.
                bundle: mounted::checked(bundle_path, &bundle)?,
                environment: mounted::checked(env_path, &environment)?,
                interpreter: interpreter_path.as_deref(),
                data: mounted::checked(&data_dir, &space)?,
                run_dir: mounted::checked(&run_dir, &run)?,
                hub_socket: match &hub_socket {
                    Some(dir) => Some(mounted::checked(&hub_socket_path, dir)?),
                    None => None,
                },
                workdir,
                command,
                limits,
                network: *network,
                volumes: &unit_volumes,
            },
        );
        let started = Self::null().and_then(|null| {
            Ok(self.systemd.start(
                &unit,
                Handles {
                    environment: Some(env_file.as_fd()),
                    log: log.as_fd(),
                    null: null.as_fd(),
                },
            )?)
        });
        if started.is_err() && !volumes.is_empty() {
            self.end_failed_start(&name);
        }
        if started.is_err() && with_network {
            // The unit did not start: what systemd may still hold of it
            // goes, and its network with it.
            let _ = self.systemd.stop(&name);
            let _ = self.systemd.reset_failed(&name);
            self.network_down(&name);
        }
        started?;
        Ok(Reply::Done)
    }

    fn start_build(&self, operation: &Operation) -> Done<Reply> {
        let Operation::StartBuild {
            build_id,
            lockfile,
            interpreter_path,
            environment_key,
            procedure,
            proxy_port,
            steps,
            bundle_path,
            rust,
            elixir,
        } = operation
        else {
            unreachable!("called for `start_build` only");
        };
        let policy = &self.policy;
        let layout = &policy.layout;
        let data = self.data_root()?;

        let build_relative = Path::new("builds").join(build_id.to_string());
        let build_dir = files::open_beneath(&data, &build_relative)?;
        let user = self
            .user_of(&build_dir, "the build's directory")
            .map_err(|e| {
                Refusal::refused(format!("{}; ask for `prepare_build` first", e.message))
            })?;
        // A Rust build: the checked selection and the toolchain's directory,
        // opened here and held until the build's unit is done with it.
        let rust_toolchain = match (procedure, rust) {
            (Procedure::RustCargo, Some(start)) => {
                check_no_cargo_config(&build_dir)?;
                if !steps.is_empty() || bundle_path.is_some() {
                    return Err(Refusal::invalid(
                        "a Rust build takes no steps and no bundle",
                    ));
                }
                check_rust_start(
                    start,
                    interpreter_path,
                    &[layout.data_dir(), layout.run_dir()],
                )
                .map_err(Refusal::invalid)?;
                Some((start, self.open_toolchain(&start.toolchain_dir, &data)?))
            }
            (Procedure::RustCargo, None) => {
                return Err(Refusal::invalid(
                    "a Rust build names its selection in `rust`",
                ));
            }
            (_, Some(_)) => {
                return Err(Refusal::invalid(
                    "`rust` belongs to the Rust procedure only",
                ));
            }
            _ => None,
        };
        // The crates that the Hub unpacked for this build: its own directory,
        // at the place that follows from the build's id.
        let crates = match rust.as_ref().and_then(|start| start.cache) {
            Some(RustCache::ScratchAndCrates) => {
                let crates = self.open_hub_dir(&data, &layout.cargo_crates(*build_id))?;
                Some((layout.cargo_crates(*build_id), crates))
            }
            _ => None,
        };
        let elixir_toolchain = match (*procedure == Procedure::ElixirMix, elixir) {
            (true, Some(start)) => {
                if !steps.is_empty() || bundle_path.is_some() {
                    return Err(Refusal::invalid(
                        "an Elixir build takes no steps and no bundle",
                    ));
                }
                check_elixir_start(
                    start,
                    interpreter_path,
                    &[layout.data_dir(), layout.run_dir(), &layout.volumes_dir()],
                )
                .map_err(Refusal::invalid)?;
                Some((start, self.open_elixir(start, &data)?))
            }
            (true, None) => {
                return Err(Refusal::invalid(
                    "an Elixir build names its toolchain in `elixir`",
                ));
            }
            (false, Some(_)) => {
                return Err(Refusal::invalid(
                    "`elixir` belongs to the Elixir procedure only",
                ));
            }
            (false, None) => None,
        };
        let environment = files::open_beneath(
            &data,
            &Path::new("envs").join(key_component(environment_key)),
        )?;
        if files::stat_fd(&environment)?.st_uid != user.uid {
            return Err(Refusal::refused(
                "the environment directory does not belong to this build",
            ));
        }

        // The lockfile: exactly the file the procedure reads.
        let expected = match procedure {
            Procedure::PythonUvLock => "uv.lock",
            Procedure::PythonPylock => "pylock.toml",
            Procedure::RRenv => "renv.lock",
            Procedure::RustCargo => "Cargo.lock",
            Procedure::ElixirMix => "mix.lock",
        };
        let build_path = layout.build(*build_id);
        if *lockfile != build_path.join("project").join(expected) {
            return Err(Refusal::invalid(format!(
                "the lockfile of this procedure is `project/{expected}` in the build's \
                 directory"
            )));
        }
        let project = files::open_beneath(&build_dir, Path::new("project"))?;
        match files::stat_at(&project, OsStr::new(expected))? {
            Some(stat) if stat.st_mode & 0o170_000 == 0o100_000 => {}
            Some(_) => return Err(Refusal::refused("the lockfile is not a regular file")),
            None => {
                return Err(Refusal::new(
                    HelperErrorCode::NotFound,
                    format!("there is no `project/{expected}` in the build's directory"),
                ));
            }
        }

        // The build's only way out: the socket of its proxy, in a
        // directory the Hub made for this build. The compile step of a Rust
        // or Elixir build has no way out and so no proxy: the Hub may have
        // removed the directory by then, and none is looked for.
        let compile = rust.as_ref().is_some_and(|r| r.phase == RustPhase::Compile)
            || elixir
                .as_ref()
                .is_some_and(|e| e.phase == BuildPhase::Compile);
        let proxy = if compile {
            None
        } else {
            let run_root = files::open_root(&policy.run_dir)?;
            let proxy_relative = Path::new("b").join(build_id.to_string());
            let proxy_dir =
                files::open_beneath(&run_root, &proxy_relative).map_err(|e| match e {
                    FileError::NotFound(_) => Refusal::refused(
                        "the build has no runtime directory with its proxy's socket; the Hub \
                         makes it before it asks for the build",
                    ),
                    e => e.into(),
                })?;
            files::share_proxy_dir(
                &proxy_dir,
                OsStr::new(BUILD_PROXY_SOCKET_NAME),
                policy.hub,
                user.gid,
            )?;
            let proxy_socket = layout.build_proxy_socket(*build_id);
            let proxy_socket_dir = proxy_socket
                .parent()
                .map(Path::to_path_buf)
                .ok_or_else(|| Refusal::failed("the proxy's socket has no directory"))?;
            Some((proxy_dir, proxy_socket, proxy_socket_dir))
        };

        // The bundle the plan's steps may read: exactly
        // `bundles/<space>/<bundle id>`, a directory of the Hub's with no
        // link on the way. Without steps no bundle is shown to a build.
        let bundle = match bundle_path {
            Some(path) if !steps.is_empty() => {
                let relative = path
                    .strip_prefix(layout.data_dir())
                    .ok()
                    .filter(|rest| {
                        let mut parts = rest.iter();
                        parts.next().is_some_and(|p| p == "bundles")
                            && parts
                                .next()
                                .and_then(|p| p.to_str())
                                .is_some_and(|p| p.parse::<SpaceId>().is_ok())
                            && parts
                                .next()
                                .and_then(|p| p.to_str())
                                .is_some_and(|p| p.parse::<BundleId>().is_ok())
                            && parts.next().is_none()
                    })
                    .ok_or_else(|| {
                        Refusal::invalid("the bundle path is not a bundle of a space")
                    })?;
                let bundle = files::open_beneath(&data, relative)?;
                self.hub_owned(&bundle, "the bundle")?;
                Some((path.clone(), bundle))
            }
            Some(_) => {
                return Err(Refusal::invalid(
                    "a bundle is named but the build has no steps",
                ));
            }
            None if !steps.is_empty() => {
                return Err(Refusal::invalid("the build has steps but names no bundle"));
            }
            None => None,
        };

        self.account(user)?;
        let log = self.open_log(&data, "logs/builds", format!("{build_id}.log"))?;
        let environment_path = layout.environment(environment_key);
        let bundle_checked = match &bundle {
            Some((path, fd)) => Some(mounted::checked(path, fd)?),
            None => None,
        };
        // Every registry of the configuration loses its provider variable;
        // the tokens go to the fetch unit of the registries the Hub names.
        let registry_names: Vec<String> = policy
            .cargo_registries
            .iter()
            .map(|r| r.name.clone())
            .collect();
        let credentials = match &rust_toolchain {
            Some((start, _)) => self.registry_credentials(&start.registry_credentials)?,
            None => Vec::new(),
        };
        let rust_unit = match &rust_toolchain {
            Some((start, fd)) => Some(RustUnit {
                start,
                toolchain: mounted::checked(&start.toolchain_dir, fd)?,
                jobs: policy.rust.cpu.ceil().clamp(1.0, f64::from(u16::MAX)) as u32,
                disk_bytes: policy.rust.disk.as_bytes(),
                registries: &registry_names,
                credentials: &credentials,
                crates: match &crates {
                    Some((path, fd)) => Some(mounted::checked(path, fd)?),
                    None => None,
                },
            }),
            None => None,
        };
        let elixir_unit = match &elixir_toolchain {
            Some((start, [elixir, erlang, mix_home])) => Some(ElixirUnit {
                start,
                elixir: mounted::checked(&start.elixir_dir, elixir)?,
                erlang: mounted::checked(&start.erlang_dir, erlang)?,
                mix_home: mounted::checked(&start.mix_home, mix_home)?,
                disk_bytes: policy.elixir_builds.disk.as_bytes(),
            }),
            None => None,
        };
        let (cpu, memory_bytes, timeout) = if elixir_unit.is_some() {
            (
                policy.elixir_builds.cpu,
                policy.elixir_builds.memory.as_bytes(),
                policy.elixir_builds.timeout.as_std(),
            )
        } else if rust_unit.is_some() {
            (
                policy.rust.cpu,
                policy.rust.memory.as_bytes(),
                policy.rust.timeout.as_std(),
            )
        } else {
            (policy.build_cpu, policy.build_memory, policy.build_timeout)
        };
        let unit = unit::build(
            &policy.host,
            &BuildParams {
                build_id: *build_id,
                user,
                build_dir: mounted::checked(&build_path, &build_dir)?,
                environment: mounted::checked(&environment_path, &environment)?,
                interpreter: interpreter_path,
                procedure: *procedure,
                proxy_port: *proxy_port,
                proxy_socket: proxy.as_ref().map(|(_, socket, _)| socket.as_path()),
                proxy_dir: match &proxy {
                    Some((fd, _, dir)) => Some(mounted::checked(dir, fd)?),
                    None => None,
                },
                cpu,
                memory_bytes,
                timeout,
                uv: &policy.uv,
                r_repository: policy.r_repository.as_deref(),
                r_platform: &policy.r_platform,
                renv_version: &policy.renv_version,
                steps,
                bundle: bundle_checked,
                resolve: None,
                rust: rust_unit,
                elixir: elixir_unit,
            },
        )
        .map_err(Refusal::refused)?;
        let null = Self::null()?;
        // systemd makes the mounts anew for each command of the build, so
        // the checked directories stay open for as long as it may run.
        let mut held = vec![build_dir, environment];
        held.extend(proxy.map(|(fd, _, _)| fd));
        held.extend(bundle.map(|(_, fd)| fd));
        held.extend(rust_toolchain.map(|(_, fd)| fd));
        held.extend(crates.map(|(_, fd)| fd));
        held.extend(elixir_toolchain.into_iter().flat_map(|(_, fds)| fds));
        self.hold(&unit.name, held);
        let started = self.systemd.start(
            &unit,
            Handles {
                environment: None,
                log: log.as_fd(),
                null: null.as_fd(),
            },
        );
        match started {
            Ok(()) => self.started(&unit.name),
            Err(_) => self.release(&unit.name),
        }
        started?;
        Ok(Reply::Done)
    }

    /// The token files of the registries a fetch step is given: each name
    /// found in the configuration, and its file checked. The files are
    /// read by systemd, never by the helper, and never named in a reply
    /// beyond the refusal that says what is wrong with one.
    fn registry_credentials(&self, names: &[String]) -> Done<Vec<(String, PathBuf)>> {
        let mut found = Vec::new();
        for name in names {
            let registry = self
                .policy
                .cargo_registries
                .iter()
                .find(|r| &r.name == name)
                .ok_or_else(|| {
                    Refusal::refused(format!(
                        "the registry `{name}` is not in `repositories.cargo_registries`"
                    ))
                })?;
            let file = registry.token_file.as_ref().ok_or_else(|| {
                Refusal::refused(format!("the registry `{name}` has no `token_file`"))
            })?;
            check_token_file(file, &self.policy.token_dirs_from).map_err(Refusal::refused)?;
            found.push((name.clone(), file.clone()));
        }
        Ok(found)
    }

    /// Opens the directory of a Rust toolchain for a build's unit. The
    /// directory is the operator's own, so it is opened as `open_root`
    /// does, and what it really is is read from the open handle: a link
    /// that leads into the Hub's data or runtime directory is refused as
    /// the directory itself is. It must hold `lib/rustlib`, as a plain
    /// directory in a plain directory, which every toolchain has; a
    /// directory of any other kind, such as `/etc/openseat`, or a home from
    /// `~/bin/cargo`, is not shown to a build.
    fn open_toolchain(&self, dir: &Path, data: &OwnedFd) -> Done<OwnedFd> {
        let layout = &self.policy.layout;
        let toolchain = files::open_root(dir)?;
        let run = files::open_root(layout.run_dir())?;
        let real = files::real_path(&toolchain)?;
        let (real_data, real_run) = (files::real_path(data)?, files::real_path(&run)?);
        if let Some(why) = toolchain_dir_refused(&real, &[&real_data, &real_run]) {
            return Err(Refusal::refused(why));
        }
        // A bind mount of the Hub's directory under another name shows the
        // same device and inode: look for them on the way up.
        let hubs = [files::stat_fd(data)?, files::stat_fd(&run)?];
        if lies_in_or_is(&real, &hubs) {
            return Err(Refusal::refused(
                "the toolchain's directory holds or lies inside the Hub's own",
            ));
        }
        let missing = || {
            Refusal::refused(format!(
                "the toolchain's directory `{}` has no `lib/rustlib`; name the directory above \
                 `bin` of a Rust toolchain",
                dir.display()
            ))
        };
        let lib = files::open_dir(&toolchain, OsStr::new("lib")).map_err(|_| missing())?;
        files::open_dir(&lib, OsStr::new("rustlib")).map_err(|_| missing())?;
        Ok(toolchain)
    }

    /// Opens the three directories of the Elixir toolchain that the request
    /// names: Elixir's, Erlang's and `mix_home`. They must be those of one
    /// entry of the helper's own configuration.
    ///
    /// The request names real places, and an entry may lead there by links,
    /// as `/usr/bin/elixir` does. So the entry is opened, following links,
    /// and its real place is read from the open handle. The directory that
    /// is held for the unit is then opened at that place and shown to be the
    /// one with the very program that was opened, by its numbers. systemd
    /// mounts it by name later, and the unit's first program compares the
    /// numbers once more (`mounted`): a name that changes in between starts
    /// nothing.
    fn open_elixir(&self, start: &ElixirStart, data: &OwnedFd) -> Done<[OwnedFd; 3]> {
        let policy = &self.policy;
        let wanted = [&start.elixir_dir, &start.erlang_dir, &start.mix_home];
        // An entry that cannot be opened is no match: the operator may have
        // removed another version than the one asked for.
        let opened = policy.elixir.iter().find_map(|entry| {
            Some([
                open_installation(&entry.path, "elixir", wanted[0])?,
                open_installation(&entry.erlang.join("bin/erl"), "erl", wanted[1])?,
                files::open_root(&entry.mix_home)
                    .ok()
                    .filter(|dir| files::real_path(dir).is_ok_and(|real| real == *wanted[2]))?,
            ])
        });
        let Some(opened) = opened else {
            return Err(Refusal::refused(
                "the Elixir toolchain of the request is not, with its Erlang and its \
                 `mix_home`, one entry of `[[interpreters.elixir]]` in the helper's \
                 configuration",
            ));
        };
        let layout = &policy.layout;
        let run = files::open_root(layout.run_dir())?;
        let mut hubs = vec![files::real_path(data)?, files::real_path(&run)?];
        let mut stats = vec![files::stat_fd(data)?, files::stat_fd(&run)?];
        // Neither must be there for a build.
        for dir in [&layout.volumes_dir(), &policy.keys_dir] {
            if let Ok(dir) = files::open_root(dir) {
                hubs.push(files::real_path(&dir)?);
                stats.push(files::stat_fd(&dir)?);
            }
        }
        let hubs: Vec<&Path> = hubs.iter().map(PathBuf::as_path).collect();
        for ((dir, fd), parts) in wanted.iter().zip(&opened).zip(ELIXIR_PARTS) {
            if toolchain_dir_refused(dir, &hubs).is_some() || lies_in_or_is(dir, &stats) {
                return Err(Refusal::refused(format!(
                    "`{}` of the Elixir toolchain is too near the root of the host, or holds or \
                     lies inside the Hub's own directories",
                    dir.display()
                )));
            }
            for part in parts {
                files::open_dir(fd, OsStr::new(part))
                    .map_err(|_| Refusal::refused(elixir_part_missing(dir, part)))?;
            }
        }
        Ok(opened)
    }

    /// Starts the unit of a resolution: the sandbox of a build, with the
    /// build's directory and the output directory `prepare_build` made,
    /// and one command, `uv pip compile`, which the helper holds. The
    /// package file is read and checked first, and the checked bytes are
    /// written back as a file of root's, mode 0444: only requirement lines
    /// and comments reach uv.
    fn start_resolve(&self, operation: &Operation) -> Done<Reply> {
        let Operation::StartResolve {
            resolve_id,
            environment_key,
            package_file: _,
            python_version,
            interpreter_path,
            proxy_port,
        } = operation
        else {
            unreachable!("called for `start_resolve` only");
        };
        let policy = &self.policy;
        let layout = &policy.layout;
        let data = self.data_root()?;

        let build_relative = Path::new("builds").join(resolve_id.to_string());
        let build_dir = files::open_beneath(&data, &build_relative)?;
        let user = self
            .user_of(&build_dir, "the resolution's directory")
            .map_err(|e| {
                Refusal::refused(format!("{}; ask for `prepare_build` first", e.message))
            })?;
        let out = files::open_beneath(
            &data,
            &Path::new("envs").join(key_component(environment_key)),
        )?;
        if files::stat_fd(&out)?.st_uid != user.uid {
            return Err(Refusal::refused(
                "the output directory does not belong to this resolution",
            ));
        }
        // The package file: a regular file of the build's user, holding
        // requirement lines and comments only (the validation already
        // fixed its path).
        let project = files::open_beneath(&build_dir, Path::new("project"))?;
        let name = OsStr::new(openseat_types::requirements::FILE_NAME);
        let (_, content) = files::read_owned_file(
            &project,
            name,
            user.uid,
            openseat_types::requirements::MAX_FILE_BYTES,
        )?;
        let text = std::str::from_utf8(&content)
            .map_err(|_| Refusal::refused("the package file is not UTF-8 text"))?;
        if let Err((number, _, why)) = openseat_types::requirements::check(text) {
            // The line is the publisher's text and is not repeated here.
            return Err(Refusal::refused(format!(
                "line {number} of the package file {why}; only requirement lines are resolved"
            )));
        }
        // uv reads exactly what was checked: the helper's own copy, which
        // the build's user cannot change, in place of that user's file.
        files::replace_with_own_file(&project, name, &content)?;

        let run_root = files::open_root(&policy.run_dir)?;
        let proxy_relative = Path::new("b").join(resolve_id.to_string());
        let proxy_dir = files::open_beneath(&run_root, &proxy_relative).map_err(|e| match e {
            FileError::NotFound(_) => Refusal::refused(
                "the resolution has no runtime directory with its proxy's socket; the Hub \
                 makes it before it asks for the resolution",
            ),
            e => e.into(),
        })?;
        files::share_proxy_dir(
            &proxy_dir,
            OsStr::new(BUILD_PROXY_SOCKET_NAME),
            policy.hub,
            user.gid,
        )?;
        let proxy_socket = layout.build_proxy_socket(*resolve_id);
        let proxy_socket_dir = proxy_socket
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| Refusal::failed("the proxy's socket has no directory"))?;

        self.account(user)?;
        let log = self.open_log(&data, "logs/builds", format!("{resolve_id}.log"))?;
        let build_path = layout.build(*resolve_id);
        let out_path = layout.environment(environment_key);
        let unit = unit::build(
            &policy.host,
            &BuildParams {
                build_id: *resolve_id,
                user,
                build_dir: mounted::checked(&build_path, &build_dir)?,
                environment: mounted::checked(&out_path, &out)?,
                interpreter: interpreter_path,
                procedure: Procedure::PythonPylock,
                proxy_port: *proxy_port,
                proxy_socket: Some(&proxy_socket),
                proxy_dir: Some(mounted::checked(&proxy_socket_dir, &proxy_dir)?),
                cpu: policy.build_cpu,
                memory_bytes: policy.build_memory,
                timeout: policy.build_timeout,
                uv: &policy.uv,
                r_repository: None,
                r_platform: "",
                renv_version: &policy.renv_version,
                steps: &[],
                bundle: None,
                resolve: Some(python_version),
                rust: None,
                elixir: None,
            },
        )
        .map_err(Refusal::refused)?;
        let null = Self::null()?;
        self.hold(&unit.name, vec![build_dir, out, proxy_dir]);
        let started = self.systemd.start(
            &unit,
            Handles {
                environment: None,
                log: log.as_fd(),
                null: null.as_fd(),
            },
        );
        match started {
            Ok(()) => self.started(&unit.name),
            Err(_) => self.release(&unit.name),
        }
        started?;
        Ok(Reply::Done)
    }

    fn held(&self) -> std::sync::MutexGuard<'_, HashMap<String, Held>> {
        self.held.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Keeps the checked directories of a unit open, so that none of them
    /// can be removed and its numbers given to another directory while
    /// systemd may still mount them by name. Directories kept for units
    /// that no longer run are let go here.
    fn hold(&self, unit: &str, directories: Vec<OwnedFd>) {
        let ended: Vec<String> = {
            let held = self.held();
            held.iter()
                .filter(|(name, entry)| entry.started && name.as_str() != unit)
                .map(|(name, _)| name.clone())
                .collect()
        };
        let ended: Vec<String> = ended
            .into_iter()
            .filter(|name| !self.is_running(name))
            .collect();
        let mut held = self.held();
        for name in ended {
            held.remove(&name);
        }
        held.insert(
            unit.to_owned(),
            Held {
                started: false,
                _directories: directories,
            },
        );
    }

    /// From now on the unit's state says whether its directories are
    /// still needed. Before, systemd may not know the unit yet.
    fn started(&self, unit: &str) {
        if let Some(entry) = self.held().get_mut(unit) {
            entry.started = true;
        }
    }

    pub(crate) fn release(&self, unit: &str) {
        self.held().remove(unit);
    }

    /// How many units have directories kept open for them.
    pub fn held_units(&self) -> usize {
        self.held().len()
    }

    fn stop(&self, unit: &str, grace_ms: u64) -> Done<Reply> {
        let stopped = stop_with_grace(
            self.systemd.as_ref(),
            self.policy.layout.prefix(),
            unit,
            Duration::from_millis(grace_ms),
            self.poll,
        );
        // A unit systemd no longer knows mounts nothing any more.
        if !self.is_known(unit) {
            self.release(unit);
        }
        // An instance can write to its runtime directory. What it left
        // there is removed here, because the Hub's user could not remove
        // another user's directories.
        if let Some(instance) = self.policy.layout.prefix().instance_of_unit(unit)
            && let Err(refusal) = self.clean_run_dir(&instance)
        {
            self.log.write(&Record {
                subject: Some(unit.to_owned()),
                ..Record::new(
                    Event::Failed,
                    format!(
                        "the runtime directory could not be cleaned: {}",
                        refusal.message
                    ),
                )
            });
        }
        // The network of an instance goes with it, also when the stop
        // itself failed: a unit that is gone needs none.
        if !self.is_known(unit) {
            self.network_down(unit);
        }
        stopped?;
        Ok(Reply::Done)
    }

    pub(crate) fn is_known(&self, unit: &str) -> bool {
        !matches!(self.systemd.status(unit), Ok(None))
    }

    fn clean_run_dir(&self, instance: &InstanceId) -> Done<()> {
        let run_root = files::open_root(&self.policy.run_dir)?;
        let run = match files::open_beneath(&run_root, &Path::new("i").join(instance.as_str())) {
            Ok(run) => run,
            Err(FileError::NotFound(_)) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let _guard = self.lock()?;
        // The socket the instance listened on is expected there.
        let removal =
            files::remove_foreign(&run, self.policy.hub.uid, Some(OsStr::new(SOCKET_NAME)))?;
        self.note_removal(
            &self.policy.layout.prefix().instance_unit(instance),
            &removal,
        );
        Ok(())
    }

    pub(crate) fn note_removal(&self, subject: &str, removal: &files::Removal) {
        if removal.suspicious() {
            self.log.write(&Record {
                subject: Some(subject.to_owned()),
                ..Record::new(
                    Event::Suspicious,
                    format!(
                        "the removed tree held {} set-id files, {} files with more than one \
                         hard link and {} sockets, pipes or devices; they were removed by \
                         name and nothing outside the tree was touched",
                        removal.set_id, removal.hard_links, removal.special
                    ),
                )
            });
        }
    }

    /// The ids in use: those the helper's own trees hold
    /// ([`Self::own_ids`]), the users of every unit systemd still knows,
    /// whatever its kind and state (C117), every id systemd gave to a
    /// dynamic user, and every user and group id of a live process (J1).
    /// Ids of the range that the name service resolves to an account the
    /// helper did not make are left out in [`Self::free_ids`].
    fn used_ids(&self, data: &OwnedFd) -> Done<BTreeSet<u32>> {
        let mut used = own_ids(data)?;
        used.extend(self.systemd.every_unit()?.into_iter().filter_map(|r| r.uid));
        used.extend(ids::dynamic_ids(&self.policy.dynamic_uid_dir).map_err(Refusal::failed)?);
        used.extend(self.processes()?.ids());
        Ok(used)
    }
}

/// Writes the account of every id of the range that the helper's own trees
/// hold, and the group of every volume. The accounts are in `/run`, so a
/// reboot removes them: the package's
/// `openseat-helper-accounts.service` runs this early in the boot, before
/// `sysinit.target` and so before any service with a dynamic user starts
/// (C121(1)), and the helper runs it again when it starts.
///
/// An id that systemd has given to a dynamic user meanwhile is not only
/// reported: every space whose data holds it gets the mark [`HELD`], and
/// nothing of that space starts until an operator has acted. Reads only
/// the helper's own trees, by descriptor; needs no systemd. Returns what
/// could not be done and every collision found.
pub fn restore_accounts(policy: &Policy) -> Vec<String> {
    // Not beside a helper that writes or removes accounts (C124(9)).
    let holder = format!(
        "openseat-helper restore-accounts (pid {}), writing the accounts again",
        std::process::id()
    );
    let _lock = match users::lock_accounts(&policy.userdb, policy.accounts_lock_wait, &holder) {
        Ok(lock) => lock,
        Err(e) => {
            return vec![format!(
                "the lock on the accounts in `{}` cannot be taken: {e}",
                policy.userdb.display()
            )];
        }
    };
    restore_accounts_locked(policy)
}

/// [`restore_accounts`], with the lock on the accounts held.
fn restore_accounts_locked(policy: &Policy) -> Vec<String> {
    // The groups of volumes, whatever the ids of the spaces answer.
    let mut problems = crate::volumes::restore_groups(policy);
    let own = files::open_root(policy.layout.data_dir())
        .map_err(Refusal::from)
        .and_then(|data| Ok((own_ids(&data)?, data)));
    let (own, data) = match own {
        Ok(own) => own,
        Err(refusal) => {
            problems.push(refusal.message);
            return problems;
        }
    };
    let dynamic = match ids::dynamic_ids(&policy.dynamic_uid_dir) {
        Ok(dynamic) => dynamic,
        Err(e) => {
            problems.push(e);
            BTreeSet::new()
        }
    };
    for id in own.into_iter().filter(|id| policy.in_range(*id)) {
        if dynamic.contains(&id) {
            let note = format!(
                "systemd gave id {id}, which this space's data holds, to a dynamic user before \
                 the helper's account of it was there (found {})",
                utc(std::time::SystemTime::now())
            );
            let held = match hold_spaces_of(&data, id, &note) {
                Ok(held) => held,
                Err(refusal) => {
                    problems.push(refusal.message);
                    Vec::new()
                }
            };
            problems.push(format!(
                "systemd has given id {id}, which the helper's data holds, to a dynamic user \
                 (`getent passwd {id}` names it); nothing of {} starts until an operator has \
                 acted: see \"A space's id is a dynamic user's\" in docs/troubleshooting.md",
                if held.is_empty() {
                    "the trees that hold it".to_owned()
                } else {
                    format!("space {}", held.join(", space "))
                }
            ));
        }
        // An id that another installation's record holds is a collision
        // too, whatever the two ranges (C156(4)): it is reported and the
        // spaces that hold it are held back, as for a dynamic user; no
        // account is written over the other's.
        if let Some(record) = users::held_by_other(&policy.userdb, policy.layout.prefix(), id) {
            let note = format!(
                "the record `{record}` of another installation on this host holds id {id}, \
                 which this space's data holds (found {})",
                utc(std::time::SystemTime::now())
            );
            let held = match hold_spaces_of(&data, id, &note) {
                Ok(held) => held,
                Err(refusal) => {
                    problems.push(refusal.message);
                    Vec::new()
                }
            };
            problems.push(format!(
                "another installation's record `{record}` holds id {id}, which the helper's \
                 data holds; nothing of {} starts until an operator has acted: give the two \
                 installations ranges (`isolation.uid_range`) that do not overlap, or remove \
                 the other's account",
                if held.is_empty() {
                    "the trees that hold it".to_owned()
                } else {
                    format!("space {}", held.join(", space "))
                }
            ));
            continue;
        }
        if let Err(e) = users::ensure_account(&policy.userdb, policy.layout.prefix(), id) {
            problems.push(e);
        }
    }
    problems
}

/// Puts the mark [`HELD`], holding `note`, into the root-owned
/// `spaces/<space>` of every space whose data directory belongs to `id`.
/// Returns the spaces.
fn hold_spaces_of(data: &OwnedFd, id: u32, note: &str) -> Done<Vec<String>> {
    let spaces = match files::open_dir(data, OsStr::new("spaces")) {
        Ok(spaces) => spaces,
        Err(FileError::NotFound(_)) => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut held = Vec::new();
    for (name, stat) in files::entries(&spaces)? {
        if stat.st_uid != 0 {
            continue;
        }
        let Ok(home) = files::open_dir(&spaces, &name) else {
            continue;
        };
        if files::stat_at(&home, OsStr::new("data"))?.is_some_and(|data| data.st_uid == id) {
            files::replace_with_own_file(&home, OsStr::new(HELD), note.as_bytes())?;
            held.push(name.to_string_lossy().into_owned());
        }
    }
    Ok(held)
}

/// The answer of a hand-over or a take that stopped: after the data was
/// renamed, never `refused` (which says that nothing changed) but `failed`,
/// with the reason; `busy` stays busy, since asking again finishes it too.
fn after_rename(refusal: Refusal, renamed: bool, what: &str) -> Refusal {
    if !renamed
        || matches!(
            refusal.code,
            HelperErrorCode::Failed | HelperErrorCode::Busy
        )
    {
        return refusal;
    }
    Refusal::failed(format!(
        "the space's data was already renamed by this {what}, which stopped: {}. Asked again \
         once that is resolved, the {what} finishes",
        refusal.message
    ))
}

/// A time as UTC text, `2026-12-05T10:00:00Z`.
pub(crate) fn utc(time: std::time::SystemTime) -> String {
    let seconds = time
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

/// The ids the helper's own trees hold: the owners of every space's data
/// directory, of every build directory and of every environment, of the
/// top of every tree in `moving`, and of every probe's directories.
fn own_ids(data: &OwnedFd) -> Done<BTreeSet<u32>> {
    let mut used = BTreeSet::new();
    for directory in ["spaces", "builds", "envs"] {
        let dir = match files::open_dir(data, OsStr::new(directory)) {
            Ok(dir) => dir,
            Err(FileError::NotFound(_)) => continue,
            Err(e) => return Err(e.into()),
        };
        for (name, stat) in files::entries(&dir)? {
            used.insert(stat.st_uid);
            if directory == "spaces" {
                // The space's user owns `data` inside.
                if let Ok(space) = files::open_dir(&dir, &name)
                    && let Some(stat) = files::stat_at(&space, OsStr::new("data"))?
                {
                    used.insert(stat.st_uid);
                }
            }
        }
    }
    // The user of a space whose data is being handed over or taken:
    // the top of the neutral form is the space's until its walk ends.
    if let Ok(moving) = files::open_dir(data, OsStr::new("moving")) {
        used.extend(files::entries(&moving)?.into_iter().map(|(_, s)| s.st_uid));
    }
    // The users of a probe that is running.
    if let Ok(probes) = files::open_dir(data, OsStr::new("probes")) {
        for (name, _) in files::entries(&probes)? {
            if let Ok(run) = files::open_dir(&probes, &name) {
                used.extend(files::entries(&run)?.into_iter().map(|(_, s)| s.st_uid));
            }
        }
    }
    Ok(used)
}

impl Helper {
    /// Every process of the host, read once. Refuses, saying what to
    /// change, when the helper cannot see the processes of other users
    /// (J2).
    pub(crate) fn processes(&self) -> Done<ids::Processes> {
        self.policy.processes().map_err(Refusal::refused)
    }

    /// [`restore_accounts`] under the helper's lock, as the helper does
    /// when it starts.
    pub fn restore_accounts(&self) -> Vec<String> {
        let _guard = self.mutex();
        let _accounts = match self.lock_accounts("writing the accounts again at its start") {
            Ok(accounts) => accounts,
            Err(refusal) => return vec![refusal.message],
        };
        restore_accounts_locked(&self.policy)
    }

    /// Chooses `count` different ids of the range that nothing uses (see
    /// [`Self::used_ids`]) and that the name service does not resolve to
    /// an account the helper did not make, and writes their accounts.
    /// Call with the lock held.
    ///
    /// systemd gives an id to a dynamic user by first creating
    /// `/run/systemd/dynamic-uid/<id>` and then asking the name service
    /// whether the id has an account. The helper does the reverse: it
    /// writes the account first and then reads that directory again. So
    /// either systemd sees the account and takes another id, or the
    /// helper sees systemd's entry and takes another id (J1).
    pub(crate) fn free_ids(&self, data: &OwnedFd, seed: &str, count: usize) -> Done<Vec<Owner>> {
        /// How many ids one question to the name service names.
        const BATCH: usize = 64;
        let used = self.used_ids(data)?;
        let (first, last) = self.policy.uid_range;
        let size = u64::from(last - first) + 1;
        let start = spread(seed) % size;
        let mut candidates = (0..size)
            .map(|step| first + ((start + step) % size) as u32)
            .filter(|id| self.policy.in_range(*id) && !used.contains(id));
        let mut found = Vec::new();
        while found.len() < count {
            let batch: Vec<u32> = candidates.by_ref().take(BATCH).collect();
            if batch.is_empty() {
                break;
            }
            let foreign =
                ids::foreign_accounts(&self.policy.getent, self.policy.layout.prefix(), &batch)
                    .map_err(Refusal::failed)?;
            for id in batch.into_iter().filter(|id| !foreign.contains(id)) {
                if found.len() == count {
                    break;
                }
                let user = Owner { uid: id, gid: id };
                // The lock file only for the account and the look at
                // systemd's list, not for the questions to the name
                // service (C130(4)).
                let _accounts = self.lock_accounts(&format!("writing the account of id {id}"))?;
                users::ensure_account(&self.policy.userdb, self.policy.layout.prefix(), id)
                    .map_err(Refusal::failed)?;
                let dynamic = ids::dynamic_ids(&self.policy.dynamic_uid_dir);
                if !dynamic.as_ref().is_ok_and(|dynamic| !dynamic.contains(&id)) {
                    users::remove_account(&self.policy.userdb, self.policy.layout.prefix(), id);
                    dynamic.map_err(Refusal::failed)?;
                    continue;
                }
                found.push(user);
            }
        }
        if found.len() < count {
            return Err(Refusal::failed(
                "every id of `isolation.uid_range` is in use; widen the range or remove \
                 spaces",
            ));
        }
        Ok(found)
    }

    /// Chooses an id of the range that nothing uses. Call with the lock
    /// held.
    fn free_id(&self, data: &OwnedFd, seed: &str) -> Done<Owner> {
        Ok(self.free_ids(data, seed, 1)?[0])
    }

    pub(crate) const ROOT: Owner = Owner { uid: 0, gid: 0 };

    fn prepare_space(&self, space: SpaceId) -> Done<Reply> {
        self.refuse_while_moving(space)?;
        let _guard = self.lock()?;
        let data = self.data_root()?;
        let reply = Reply::Path {
            path: self.policy.layout.space_data(space),
        };
        self.refuse_unfinished_move(&data, space)?;
        let spaces = files::ensure_dir(&data, OsStr::new("spaces"), self.policy.hub, 0o700)?;
        let name = space.to_string();
        if let Some(home) = self.space_home(&data, space)?
            && files::stat_at(&home, OsStr::new("data"))?.is_some()
        {
            // Prepared before: the same directory and the same user.
            let existing = files::open_dir(&home, OsStr::new("data"))?;
            self.user_of(&existing, "the space's data directory")?;
            return Ok(reply);
        }
        // The id first: when none is free, nothing is made.
        let user = self.free_id(&data, &name)?;
        // The directory around `data` is root's, so that nobody but the
        // helper can replace `data`.
        let home = files::ensure_dir(&spaces, OsStr::new(&name), Self::ROOT, 0o755)?;
        Self::root_owned(&home)?;
        files::create_dir(&home, OsStr::new("data"), user, 0o700)?;
        Ok(reply)
    }

    fn remove_space(&self, space: SpaceId) -> Done<Reply> {
        self.refuse_while_moving(space)?;
        let _guard = self.lock()?;
        let data = self.data_root()?;
        let name = space.to_string();
        let spaces = match files::open_dir(&data, OsStr::new("spaces")) {
            Ok(spaces) => Some(spaces),
            Err(FileError::NotFound(_)) => None,
            Err(e) => return Err(e.into()),
        };
        let here = match &spaces {
            Some(spaces) => files::stat_at(spaces, OsStr::new(&name))?.is_some(),
            None => false,
        };
        // The user of the space's data directory here.
        let mut users = Vec::new();
        if let Some(spaces) = &spaces
            && let Ok(home) = files::open_dir(spaces, OsStr::new(&name))
            && let Some(stat) = files::stat_at(&home, OsStr::new("data"))?
            && self.policy.in_range(stat.st_uid)
        {
            users.push(stat.st_uid);
        }
        // A neutral form whose top is still a user's of the range is half
        // given: a hand-over that stopped part way. It is the space's, and
        // goes with it; its id is held only until then (C117(3)). One
        // whose top is the Hub's user's is the Hub's to remove.
        let moving = match files::open_dir(&data, OsStr::new("moving")) {
            Ok(moving) => Some(moving),
            Err(FileError::NotFound(_)) => None,
            Err(e) => return Err(e.into()),
        };
        let half_given = match &moving {
            Some(moving) => files::stat_at(moving, OsStr::new(&name))?
                .filter(|stat| self.policy.in_range(stat.st_uid))
                .map(|stat| stat.st_uid),
            None => None,
        };
        users.extend(half_given);
        if !here && half_given.is_none() {
            return Err(Refusal::new(
                HelperErrorCode::NotFound,
                format!("space {space} has no data directory"),
            ));
        }
        // While a unit or a process of the space's user is there, its id
        // must not become free.
        for uid in &users {
            self.refuse_while_in_use(Owner {
                uid: *uid,
                gid: *uid,
            })?;
        }
        // The account goes first, then the directories that hold the id.
        for uid in &users {
            self.remove_account(*uid)?;
        }
        if let Some(spaces) = &spaces
            && let Some(removal) = files::remove_tree(spaces, OsStr::new(&name))?
        {
            self.note_removal(&format!("space {space}"), &removal);
        }
        if let Some(moving) = &moving
            && half_given.is_some()
            && let Some(removal) = files::remove_tree(moving, OsStr::new(&name))?
        {
            self.note_removal(&format!("the neutral form of space {space}"), &removal);
        }
        Ok(Reply::Done)
    }

    fn prepare_build(&self, build: BuildId, key: &str) -> Done<Reply> {
        let guard = self.lock()?;
        let data = self.data_root()?;
        let builds = files::open_dir(&data, OsStr::new("builds"))?;
        let name = build.to_string();
        let build_dir = files::open_dir(&builds, OsStr::new(&name))?;
        // The Hub made and filled it; a directory already given to a
        // build is not given twice.
        self.hub_owned(&build_dir, "the build's directory")?;
        let envs = files::ensure_dir(&data, OsStr::new("envs"), self.policy.hub, 0o700)?;
        if files::stat_at(&envs, key_component(key))?.is_some() {
            // Never hand an existing environment to a build: instances
            // may be running from it.
            return Err(Refusal::refused("the environment directory exists already"));
        }
        let user = self.free_id(&data, &name)?;
        // From here on the id is in use, as the owner of this directory
        // ([`own_ids`]), and the environment is another request's no more.
        let environment = files::create_dir(&envs, key_component(key), user, 0o700)?;
        drop(guard);
        // The files without the lock, for a kept `target` directory has many.
        // Other requests about this build wait (`working_on`). Its directory
        // stays the Hub's until the end, so that nobody else gets to a file
        // that has its new owner already.
        self.move_step(MoveStep::BuildGiven);
        let given = files::hand_over_inside(
            &build_dir,
            user,
            Modes::OwnerWritable,
            files::GiveLimits {
                entries: files::MAX_HAND_OVER_ENTRIES,
                until: Some(Instant::now() + CARGO_WORK_LIMIT),
            },
        );
        let _guard = self.lock()?;
        // A request about another build that names the same environment may
        // have removed it, and another one made it again: then the id may be
        // that one's.
        let environment = files::stat_fd(&environment)?;
        let held = files::stat_at(&envs, key_component(key))?.is_some_and(|stat| {
            (stat.st_dev, stat.st_ino) == (environment.st_dev, environment.st_ino)
        });
        if !held {
            return Err(Refusal::refused(
                "the environment directory was removed while the build was prepared",
            ));
        }
        let given = given.and_then(|_| {
            files::hand_over_top(&build_dir, OsStr::new(&name), user, Modes::OwnerWritable)
        });
        if let Err(error) = given {
            // The empty directory of the environment goes, and with it the id.
            files::remove_tree(&envs, key_component(key))?;
            self.remove_account_even_if_busy(user.uid);
            return Err(error.into());
        }
        Ok(Reply::Done)
    }

    fn build_is_running(&self, build: BuildId) -> Done<bool> {
        use openseat_types::helper_protocol::UnitState;
        Ok(self
            .systemd
            .status(&self.policy.layout.prefix().build_unit(build))?
            .is_some_and(|r| matches!(r.info.state, UnitState::Activating | UnitState::Active)))
    }

    /// Removes the environment `key` if it is unfinished: if it belongs to
    /// a user of the id range and not to the Hub.
    fn remove_unfinished(&self, data: &OwnedFd, key: &str, subject: &str) -> Done<bool> {
        let envs = match files::open_dir(data, OsStr::new("envs")) {
            Ok(envs) => envs,
            Err(FileError::NotFound(_)) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        match files::stat_at(&envs, key_component(key))? {
            Some(stat) if self.policy.in_range(stat.st_uid) => {
                if let Some(removal) = files::remove_tree(&envs, key_component(key))? {
                    self.note_removal(subject, &removal);
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn remove_build(&self, build: BuildId, key: &str) -> Done<Reply> {
        let _guard = self.lock()?;
        if self.build_is_running(build)? {
            return Err(Refusal::refused(
                "the build's unit is still running; stop it first",
            ));
        }
        self.release(&self.policy.layout.prefix().build_unit(build));
        let data = self.data_root()?;
        let subject = self.policy.layout.prefix().build_unit(build);
        let mut found = self.remove_unfinished(&data, key, &subject)?;
        match files::open_dir(&data, OsStr::new("builds")) {
            Ok(builds) => {
                // The account of the build's user goes with its directory.
                if let Some(stat) = files::stat_at(&builds, OsStr::new(&build.to_string()))?
                    && self.policy.in_range(stat.st_uid)
                {
                    self.remove_account(stat.st_uid)?;
                }
                if let Some(removal) = files::remove_tree(&builds, OsStr::new(&build.to_string()))?
                {
                    self.note_removal(&subject, &removal);
                    found = true;
                }
            }
            Err(FileError::NotFound(_)) => {}
            Err(e) => return Err(e.into()),
        }
        if found {
            Ok(Reply::Done)
        } else {
            Err(Refusal::new(
                HelperErrorCode::NotFound,
                format!("build {build} has no directory"),
            ))
        }
    }

    fn finish_build(&self, build: BuildId, key: &str) -> Done<Reply> {
        let _guard = self.lock()?;
        // The hand-over looks at every file once. Nothing may still be
        // writing to the tree.
        if self.build_is_running(build)? {
            return Err(Refusal::refused(
                "the build's unit is still running; an environment is handed over only \
                 after its build ended",
            ));
        }
        self.release(&self.policy.layout.prefix().build_unit(build));
        let data = self.data_root()?;
        let builds = files::open_dir(&data, OsStr::new("builds"))?;
        let name = build.to_string();
        let build_dir = files::open_dir(&builds, OsStr::new(&name))?;
        let user = self.user_of(&build_dir, "the build's directory")?;
        let envs = files::open_dir(&data, OsStr::new("envs"))?;
        let environment = files::open_dir(&envs, key_component(key))?;
        if files::stat_fd(&environment)?.st_uid != user.uid {
            return Err(Refusal::refused(
                "the environment directory does not belong to this build",
            ));
        }
        let subject = self.policy.layout.prefix().build_unit(build);
        let handed = files::hand_over(&envs, key_component(key), self.policy.hub, Modes::ReadOnly);
        if let Err(error) = handed {
            // A tree that was refused may be partly changed and is not
            // trusted: it goes, with the build's directory.
            let _ = files::remove_tree(&envs, key_component(key));
            let _ = files::remove_tree(&builds, OsStr::new(&name));
            let refusal = Refusal::from(error);
            return Err(Refusal::new(
                refusal.code,
                format!(
                    "the environment was not handed over and has been removed: {}",
                    refusal.message
                ),
            ));
        }
        if let Some(removal) = files::remove_tree(&builds, OsStr::new(&name))? {
            self.note_removal(&subject, &removal);
        }
        // The build's directory is gone: "busy" now would leave the Hub
        // asking about a build that is finished.
        self.remove_account_even_if_busy(user.uid);
        Ok(Reply::Done)
    }
}

/// The most a fetch may leave for the Hub's store of crates; what is more is
/// left. The Hub has limits of its own when it takes the files in.
const COLLECTED_FILES: usize = 5_000;
const COLLECTED_FILE_BYTES: u64 = 200 << 20;
const COLLECTED_BYTES: u64 = 2 << 30;
/// How many registries' directories are looked at.
const COLLECTED_REGISTRIES: usize = 64;

/// How long a request of a cached build works on files: less than the Hub waits
/// for the answer, so that the Hub is told.
const CARGO_WORK_LIMIT: Duration = Duration::from_secs(5 * 60);

/// The most files and directories a kept `target` directory may have.
const MAX_TARGET_ENTRIES: u64 = 500_000;

/// The cache of Rust builds (protocol 11, RS-22). Everything in a build's
/// scratch directory was written by hostile code. It is reached through
/// handles alone, no link is followed, and nothing of it is run or read for
/// its meaning. What is kept goes to the Hub's user, into directories that
/// the Hub's user alone can enter.
impl Helper {
    /// Opens a directory of the data directory that must be the Hub's user's
    /// own; no link is followed and no mount is entered on the way.
    fn open_hub_dir(&self, data: &OwnedFd, path: &Path) -> Done<OwnedFd> {
        let relative = self.in_data(path)?;
        let mut dir = data
            .try_clone()
            .map_err(|e| Refusal::failed(format!("cannot copy a descriptor: {e}")))?;
        for part in relative {
            dir = files::open_dir_here(&dir, part)?
                .ok_or_else(|| Refusal::refused("something is mounted in the cache"))?;
            self.hub_owned(&dir, "a directory of the cache")?;
        }
        Ok(dir)
    }

    /// As [`Self::open_hub_dir`]; what is not there is made.
    fn make_hub_dir(&self, data: &OwnedFd, path: &Path) -> Done<OwnedFd> {
        let relative = self.in_data(path)?;
        let mut dir = data
            .try_clone()
            .map_err(|e| Refusal::failed(format!("cannot copy a descriptor: {e}")))?;
        for part in relative {
            files::ensure_dir(&dir, part, self.policy.hub, 0o700)?;
            dir = files::open_dir_here(&dir, part)?
                .ok_or_else(|| Refusal::refused("something is mounted in the cache"))?;
            self.hub_owned(&dir, "a directory of the cache")?;
        }
        Ok(dir)
    }

    /// The part of a path of the layout beneath the data directory.
    fn in_data<'a>(&self, path: &'a Path) -> Done<&'a Path> {
        path.strip_prefix(self.policy.layout.data_dir())
            .map_err(|_| Refusal::failed("the cache is not in the data directory"))
    }

    fn refuse_running_build(&self, build: BuildId) -> Done<()> {
        if self.build_is_running(build)? {
            return Err(Refusal::refused("the build's unit is still running"));
        }
        Ok(())
    }

    fn collect_crates(&self, build: BuildId) -> Done<Reply> {
        self.refuse_running_build(build)?;
        let data = self.data_root()?;
        let scratch = files::open_beneath(&data, &Path::new("builds").join(build.to_string()))?;
        let user = self.user_of(&scratch, "the build's directory")?;
        let mut cache = scratch;
        for part in ["cargo-home", "registry", "cache"] {
            cache = match files::open_dir_here(&cache, OsStr::new(part)) {
                Ok(Some(dir)) => dir,
                Ok(None) => return Err(Refusal::refused("something is mounted in the build")),
                // Nothing was downloaded.
                Err(FileError::NotFound(_)) => return Ok(Reply::Done),
                Err(e) => return Err(e.into()),
            };
        }
        let name = build.to_string();
        let (parent, to) = {
            let _guard = self.lock()?;
            let parent = self.make_hub_dir(&data, &self.policy.layout.cargo_all_incoming())?;
            // What an earlier request left.
            files::remove_tree(&parent, OsStr::new(&name))?;
            let to = files::create_dir(&parent, OsStr::new(&name), self.policy.hub, 0o700)?;
            (parent, to)
        };
        let copied = self.copy_crates(&cache, user, &to);
        if copied.is_err() {
            let _ = files::remove_tree(&parent, OsStr::new(&name));
        }
        copied?;
        Ok(Reply::Done)
    }

    /// Copies the archives of every registry's directory in `cache`.
    fn copy_crates(&self, cache: &OwnedFd, user: Owner, to: &OwnedFd) -> Done<()> {
        let mut copies = files::PlainCopies {
            to: to.as_fd(),
            from: user,
            owner: self.policy.hub,
            files_left: COLLECTED_FILES,
            made: 0,
            bytes_left: COLLECTED_BYTES,
            file_bytes: COLLECTED_FILE_BYTES,
            until: Some(Instant::now() + CARGO_WORK_LIMIT),
        };
        for registry in files::names(cache.as_fd(), COLLECTED_REGISTRIES)? {
            // A link and a file are left.
            let Ok(Some(registry)) = files::open_dir_here(cache, &registry) else {
                continue;
            };
            copies.take(registry.as_fd(), ".crate")?;
        }
        Ok(())
    }

    fn take_target(&self, build: BuildId, space: SpaceId, slot: &str) -> Done<Reply> {
        let _guard = self.lock()?;
        let data = self.data_root()?;
        let scratch = files::open_beneath(&data, &Path::new("builds").join(build.to_string()))?;
        // Before `prepare_build` only, which gives all of it to the build.
        self.hub_owned(&scratch, "the build's directory")?;
        let slots = match self.open_hub_dir(&data, &self.policy.layout.cargo_targets(space)) {
            Ok(slots) => slots,
            Err(e) if e.code == HelperErrorCode::NotFound => {
                return Ok(Reply::Target { moved: false });
            }
            Err(e) => return Err(e),
        };
        let slot = OsStr::new(slot);
        match files::open_dir_here(&slots, slot) {
            Ok(Some(target)) => self.hub_owned(&target, "the kept `target` directory")?,
            Ok(None) => return Err(Refusal::refused("something is mounted in the cache")),
            Err(FileError::NotFound(_)) => return Ok(Reply::Target { moved: false }),
            Err(e) => return Err(e.into()),
        }
        files::move_over_empty(&slots, slot, &scratch, OsStr::new("target"))?;
        Ok(Reply::Target { moved: true })
    }

    fn keep_target(&self, build: BuildId, space: SpaceId, slot: &str) -> Done<Reply> {
        self.refuse_running_build(build)?;
        let data = self.data_root()?;
        let scratch = files::open_beneath(&data, &Path::new("builds").join(build.to_string()))?;
        let user = self.user_of(&scratch, "the build's directory")?;
        let places = self.policy.layout.cargo_targets(space);
        let slot = OsStr::new(slot);
        let slots = {
            let _guard = self.lock()?;
            self.make_hub_dir(&data, &places)?
        };
        // Another build of the space was first. Its directory stays.
        if files::stat_at(&slots, slot)?.is_some() {
            return Ok(Reply::Target { moved: false });
        }
        let target = OsStr::new("target");
        if files::open_dir_here(&scratch, target)?.is_none() {
            return Err(Refusal::refused("something is mounted in the build"));
        }
        // A tree that is refused stays in the scratch directory, which goes
        // with the build.
        files::hand_back(
            &scratch,
            target,
            user,
            self.policy.hub,
            files::BackLimits {
                bytes: self.policy.rust.disk.as_bytes(),
                entries: MAX_TARGET_ENTRIES,
                until: Some(Instant::now() + CARGO_WORK_LIMIT),
            },
        )?;
        match self.place_new(&scratch, target, &slots, slot) {
            Ok(()) => Ok(Reply::Target { moved: true }),
            Err(_) if files::stat_at(&slots, slot)?.is_some() => Ok(Reply::Target { moved: false }),
            Err(e) => Err(e.into()),
        }
    }
}

/// The operations of a move (protocol 4, C78): the space's data becomes the
/// neutral form `moving/<space>` of the data directory, a tree of the Hub's
/// user, and back.
///
/// The trees are hostile: the space's own user wrote the data, and the
/// Hub's user wrote the neutral form. So every entry is reached through
/// the descriptor of its parent without following a link, and every one
/// that is changed is checked with `fstat` on the descriptor that is then
/// changed (`files::give_space_tree`, the shim's walk). Only entries of the
/// two users of the move are changed; anything else stops the walk.
///
/// Both moves are repeatable. A hand-over renames the data first and gives
/// the top of the tree last: while the top is still the space's user's,
/// a second call knows the user and finishes the walk. A take gives the top
/// first, right after the rename and under the lock in which the user was
/// chosen, so a second call finds the user there and nothing else is given
/// the same id meanwhile.
impl Helper {
    fn spaces(&self) -> std::sync::MutexGuard<'_, HashMap<SpaceId, SpaceUse>> {
        self.spaces.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Takes the space for an operation of a move: refused while another
    /// one works on it or one of its units is being started.
    fn moving(&self, space: SpaceId) -> Done<SpaceTaken<'_>> {
        let mut spaces = self.spaces();
        let entry = spaces.entry(space).or_default();
        // Both are busy, not refused: the same request asked again once
        // the other is done can succeed (C117(4)).
        if entry.moving {
            let message = self.busy_since(
                "another request is moving this space's data; ask again when it is done",
                entry.since,
            );
            return Err(Refusal::new(HelperErrorCode::Busy, message));
        }
        if entry.starting > 0 {
            return Err(Refusal::new(
                HelperErrorCode::Busy,
                "a unit of this space is being started; stop the space's instances and runs \
                 first",
            ));
        }
        entry.moving = true;
        entry.since = Some(std::time::SystemTime::now());
        Ok(SpaceTaken {
            helper: self,
            space,
            moving: true,
        })
    }

    /// Takes the unit `name` for its start. Two starts of one unit would
    /// both find that it is not there, and the one systemd then refuses
    /// would end the other's unit and network as its own failed start.
    pub(crate) fn starting_unit(&self, name: &str) -> Done<UnitTaken<'_>> {
        let mut units = self
            .starting_units
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !units.insert(name.to_owned()) {
            return Err(Refusal::new(
                HelperErrorCode::Busy,
                format!("another request is starting the unit `{name}`"),
            ));
        }
        Ok(UnitTaken(&self.starting_units, name.to_owned()))
    }

    /// Takes the space for the start of one of its units: refused while
    /// its data moves. Starts of one space do not exclude each other.
    pub(crate) fn starting(&self, space: SpaceId) -> Done<SpaceTaken<'_>> {
        let mut spaces = self.spaces();
        let entry = spaces.entry(space).or_default();
        if entry.moving {
            return Err(Refusal::refused(
                "the space's data is being moved; nothing of the space starts meanwhile",
            ));
        }
        entry.starting += 1;
        drop(spaces);
        let taken = SpaceTaken {
            helper: self,
            space,
            moving: false,
        };
        // No unit starts on a tree whose top is not yet the space's: what
        // marks it is changed only while an operation of a move holds the
        // space, which this start now excludes.
        let data = self.data_root()?;
        self.refuse_unfinished_move(&data, space)?;
        self.refuse_id_held_elsewhere(&data, space)?;
        Ok(taken)
    }

    /// Refuses a start of a space whose id something else uses (C121(2)):
    /// the mark [`HELD`] from a restore of the accounts, the id in systemd's
    /// directory of dynamic users, or a process with the id that is not in
    /// one of the space's own units. Nothing of a space starts as an id
    /// another program has.
    fn refuse_id_held_elsewhere(&self, data: &OwnedFd, space: SpaceId) -> Done<()> {
        let Some(home) = self.space_home(data, space)? else {
            return Ok(());
        };
        let where_to_look = "see \"A space's id is a dynamic user's\" in docs/troubleshooting.md";
        if files::stat_at(&home, OsStr::new(HELD))?.is_some() {
            let note = files::read_owned_file(&home, OsStr::new(HELD), 0, 4096)
                .map(|(_, note)| String::from_utf8_lossy(&note).into_owned())
                .unwrap_or_default();
            return Err(Refusal::refused(format!(
                "nothing of this space starts until an operator has acted: {note}; \
                 {where_to_look}, then remove `spaces/{space}/{HELD}`"
            )));
        }
        let Some(stat) = files::stat_at(&home, OsStr::new("data"))? else {
            return Ok(());
        };
        let id = stat.st_uid;
        if !self.policy.in_range(id) {
            // Not an id the helper gave: the start refuses it with what
            // is wrong.
            return Ok(());
        }
        if ids::dynamic_ids(&self.policy.dynamic_uid_dir)
            .map_err(Refusal::failed)?
            .contains(&id)
        {
            return Err(Refusal::refused(format!(
                "id {id} of this space is held by a dynamic user of systemd \
                 (`{}/{id}`; `getent passwd {id}` names it), so nothing of the space starts \
                 as it; {where_to_look}",
                self.policy.dynamic_uid_dir.display()
            )));
        }
        let processes = self.processes()?;
        let pids = processes.all_of(id);
        if pids.is_empty() {
            return Ok(());
        }
        let own: HashSet<String> = self
            .systemd
            .every_unit()?
            .into_iter()
            .filter(|record| record.uid == Some(id))
            .map(|record| record.info.unit)
            .collect();
        for pid in pids {
            // A process that ended since the list counts for nothing
            // (C124(7)).
            let held_by = match processes.unit_of(*pid) {
                ids::Place::Gone => continue,
                ids::Place::Unit(unit) if own.contains(&unit) => continue,
                ids::Place::Unit(unit) => format!("unit `{unit}`"),
                ids::Place::NoUnit => "in no unit".to_owned(),
                ids::Place::Unknown(why) => format!("whose place cannot be read: {why}"),
            };
            return Err(Refusal::refused(format!(
                "process {pid} ({held_by}) runs as id {id} of this space and is not one of \
                 the space's units, so nothing of the space starts as it; {where_to_look}"
            )));
        }
        Ok(())
    }

    /// `what` and, once the space has been busy longer than
    /// [`Policy::busy_report_after`], since when (C121(5)).
    fn busy_since(&self, what: &str, since: Option<std::time::SystemTime>) -> String {
        let Some(since) = since else {
            return what.to_owned();
        };
        let held = since.elapsed().unwrap_or_default();
        if held < self.policy.busy_report_after {
            return what.to_owned();
        }
        format!("{what}; busy since {} ({} s)", utc(since), held.as_secs())
    }

    /// Busy while an operation of a move works on the space: asked again
    /// once it is done, the request can succeed (J10).
    fn refuse_while_moving(&self, space: SpaceId) -> Done<()> {
        let since = match self.spaces().get(&space) {
            Some(entry) if entry.moving => entry.since,
            _ => return Ok(()),
        };
        Err(Refusal::new(
            HelperErrorCode::Busy,
            self.busy_since(MOVE_WORKS, since),
        ))
    }

    /// Refuses while what a move left is there: a neutral form of the
    /// space in `moving`, or the mark of a take whose walk has not ended
    /// (J9). Only repeating the hand-over or the take, or `remove_space`,
    /// ends it.
    fn refuse_unfinished_move(&self, data: &OwnedFd, space: SpaceId) -> Done<()> {
        let name = space.to_string();
        let handed = match files::open_dir(data, OsStr::new("moving")) {
            Ok(moving) => files::stat_at(&moving, OsStr::new(&name))?.is_some(),
            Err(FileError::NotFound(_)) => false,
            Err(e) => return Err(e.into()),
        };
        let taking = match self.space_home(data, space)? {
            Some(home) => files::stat_at(&home, OsStr::new(TAKING))?.is_some(),
            None => false,
        };
        if handed || taking {
            return Err(Refusal::refused(MOVE_UNFINISHED));
        }
        Ok(())
    }

    /// Refuses while systemd knows any unit whose user is the space's,
    /// whatever its kind and state (an exited unit that remains, a failed
    /// one), and while any process runs as that user (C117(1)): the
    /// space's data must not change under a move, and its id must not be
    /// given to another space.
    ///
    /// A unit that systemd still knows only because it was stopped a
    /// moment ago (inactive or deactivating, without a failure) is a
    /// transient state: when nothing else holds the user, the answer is
    /// busy (J10).
    ///
    /// A process in a unit that is stopping is part of that unit's stop:
    /// busy too (C121(5)). A space that stays busy this way longer than
    /// [`Policy::busy_report_after`] is answered with since when.
    fn refuse_while_in_use(&self, user: Owner) -> Done<()> {
        let result = self.in_use(user);
        let mut settling = self
            .settling_since
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match result {
            Err(refusal) if refusal.code == HelperErrorCode::Busy => {
                let since = *settling
                    .entry(user.uid)
                    .or_insert_with(std::time::SystemTime::now);
                drop(settling);
                Err(Refusal::new(
                    HelperErrorCode::Busy,
                    self.busy_since(&refusal.message, Some(since)),
                ))
            }
            other => {
                settling.remove(&user.uid);
                other
            }
        }
    }

    fn in_use(&self, user: Owner) -> Done<()> {
        let known: Vec<_> = self
            .systemd
            .every_unit()?
            .into_iter()
            .filter(|record| record.uid == Some(user.uid))
            .collect();
        if let Some(record) = known.iter().find(|record| !record.settling) {
            return Err(Refusal::refused(format!(
                "the unit `{}` of this space's user is known to systemd ({}); stop the \
                 space's instances and runs and have systemd forget them first",
                record.info.unit,
                format!("{:?}", record.info.state).to_lowercase()
            )));
        }
        let processes = self.processes()?;
        let mut stopping = Vec::new();
        for pid in processes.all_of(user.uid) {
            // A process that ended since the list counts for nothing: what
            // is left decides (C124(7)).
            let held_by = match processes.unit_of(*pid) {
                ids::Place::Gone => continue,
                ids::Place::Unit(unit) if known.iter().any(|record| record.info.unit == unit) => {
                    stopping.push(*pid);
                    continue;
                }
                ids::Place::Unit(unit) => format!("unit `{unit}`, which is not stopping"),
                ids::Place::NoUnit => "in no unit".to_owned(),
                ids::Place::Unknown(why) => format!("whose place cannot be read: {why}"),
            };
            return Err(Refusal::refused(format!(
                "process {pid} ({held_by}) runs as this space's user; it must end first"
            )));
        }
        if !known.is_empty() {
            let units: Vec<String> = known
                .iter()
                .map(|record| format!("`{}`", record.info.unit))
                .collect();
            let left = if stopping.is_empty() {
                "stopped a moment ago, still known to systemd".to_owned()
            } else {
                format!(
                    "stopping, with process {} left",
                    stopping
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            return Err(Refusal::new(
                HelperErrorCode::Busy,
                format!(
                    "held by the unit {} of this space's user ({left}); ask again in a moment",
                    units.join(", ")
                ),
            ));
        }
        Ok(())
    }

    /// The directory `spaces/<space>`, root's, if there is one.
    fn space_home(&self, data: &OwnedFd, space: SpaceId) -> Done<Option<OwnedFd>> {
        let spaces = match files::open_dir(data, OsStr::new("spaces")) {
            Ok(spaces) => spaces,
            Err(FileError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let home = match files::open_dir(&spaces, OsStr::new(&space.to_string())) {
            Ok(home) => home,
            Err(FileError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Self::root_owned(&home)?;
        Ok(Some(home))
    }

    fn root_owned(home: &OwnedFd) -> Done<()> {
        if files::stat_fd(home)?.st_uid != 0 {
            return Err(Refusal::refused(
                "the space's directory was not made by the helper",
            ));
        }
        Ok(())
    }

    /// The directory `moving`, the Hub's, made when it is missing.
    fn moving_dir(&self, data: &OwnedFd) -> Done<OwnedFd> {
        let moving = files::ensure_dir(data, OsStr::new("moving"), self.policy.hub, 0o700)?;
        self.hub_owned(&moving, "the directory `moving`")?;
        Ok(moving)
    }

    /// The owner of the top of a tree of a move: a user of the range, the
    /// Hub's user (`None`), or a refusal.
    fn mover_of(&self, top: &OwnedFd, what: &str) -> Done<Option<Owner>> {
        let stat = files::stat_fd(top)?;
        if stat.st_uid == self.policy.hub.uid && stat.st_gid == self.policy.hub.gid {
            return Ok(None);
        }
        self.user_of(top, what).map(Some)
    }

    fn same_dir(a: &OwnedFd, b: &OwnedFd) -> Done<bool> {
        let (a, b) = (files::stat_fd(a)?, files::stat_fd(b)?);
        Ok(a.st_dev == b.st_dev && a.st_ino == b.st_ino)
    }

    fn space_data_empty(&self, space: SpaceId) -> Done<Reply> {
        let _taken = self.moving(space)?;
        let _guard = self.lock()?;
        let data = self.data_root()?;
        // Not "empty" while the data is in `moving` or half taken (J9).
        self.refuse_unfinished_move(&data, space)?;
        let Some(home) = self.space_home(&data, space)? else {
            return Ok(Reply::Empty { empty: true });
        };
        let dir = match files::open_dir(&home, OsStr::new("data")) {
            Ok(dir) => dir,
            Err(FileError::NotFound(_)) => return Ok(Reply::Empty { empty: true }),
            Err(e) => return Err(e.into()),
        };
        let user = self.user_of(&dir, "the space's data directory")?;
        self.refuse_while_in_use(user)?;
        Ok(Reply::Empty {
            empty: files::is_empty(&dir)?,
        })
    }

    /// Once the data has been renamed (by this call or an earlier one),
    /// a hand-over never answers `refused`: what stops it is `failed`, and a
    /// repeat finishes it (C121(6)).
    fn hand_over_space(&self, space: SpaceId, stop: &dyn Fn() -> bool) -> Done<Reply> {
        let renamed = std::cell::Cell::new(false);
        self.hand_over(space, stop, &renamed)
            .map_err(|refusal| after_rename(refusal, renamed.get(), "hand-over"))
    }

    fn hand_over(
        &self,
        space: SpaceId,
        stop: &dyn Fn() -> bool,
        renamed: &std::cell::Cell<bool>,
    ) -> Done<Reply> {
        let _taken = self.moving(space)?;
        let name = space.to_string();
        let hub = self.policy.hub;
        let reply = Reply::Path {
            path: self.policy.layout.moving(space),
        };
        // Where things are, under the lock.
        let (tree, user, fresh) = {
            let _guard = self.lock()?;
            let data = self.data_root()?;
            let moving = self.moving_dir(&data)?;
            let home = self.space_home(&data, space)?;
            let here = match &home {
                Some(home) => files::stat_at(home, OsStr::new("data"))?.is_some(),
                None => false,
            };
            let handed = files::stat_at(&moving, OsStr::new(&name))?.is_some();
            match (home, here, handed) {
                (Some(_), true, true) => {
                    return Err(Refusal::refused(
                        "the space has a data directory here and a neutral form in `moving` \
                         both; one of them must be removed by the operator",
                    ));
                }
                (Some(home), true, false) => {
                    let tree = files::open_dir(&home, OsStr::new("data"))?;
                    let user = self.user_of(&tree, "the space's data directory")?;
                    self.refuse_while_in_use(user)?;
                    (tree, Some(user), true)
                }
                (_, _, true) => {
                    // Handed over before, or interrupted: finish or
                    // confirm it.
                    let tree = files::open_dir(&moving, OsStr::new(&name))?;
                    let user = self.mover_of(&tree, "the neutral form of the space")?;
                    if let Some(user) = user {
                        // Half given: the data was renamed by an earlier
                        // call.
                        renamed.set(true);
                        self.refuse_while_in_use(user)?;
                    }
                    (tree, user, false)
                }
                _ => {
                    return Err(Refusal::new(
                        HelperErrorCode::NotFound,
                        format!("space {space} has no data directory here to hand over"),
                    ));
                }
            }
        };
        if fresh {
            // The whole tree is checked before anything changes, so that
            // a refused tree stays the space's, where it was. Without the
            // lock: no unit of the space runs or starts meanwhile, and
            // nobody else can write to the space's directory.
            files::give_space_tree(&tree, user, hub, false, stop)?;
            let _guard = self.lock()?;
            let data = self.data_root()?;
            let moving = self.moving_dir(&data)?;
            let home = self
                .space_home(&data, space)?
                .ok_or_else(|| Refusal::refused("the space's directory went away"))?;
            let again = files::open_dir(&home, OsStr::new("data"))?;
            if !Self::same_dir(&again, &tree)? {
                return Err(Refusal::refused(
                    "the space's data directory was replaced meanwhile",
                ));
            }
            if let Some(user) = user {
                self.refuse_while_in_use(user)?;
            }
            self.place_new(&home, OsStr::new("data"), &moving, OsStr::new(&name))?;
            renamed.set(true);
            // A take that stopped half way marked the space; its data is
            // now the neutral form, which this hand-over finishes.
            files::remove_own_file(&home, OsStr::new(TAKING))?;
        }
        // The walk: every entry of the space's user becomes the Hub's
        // user's, the top last.
        files::give_space_tree(&tree, user, hub, true, stop)?;
        let _guard = self.lock()?;
        // The account goes before the id is freed, and both under the
        // lock: the id is free once the top is the Hub's (C117(3)), and a
        // space given it next must not find this one's account. A last
        // look first: no unit or process of the id when it is freed (J8).
        if let Some(user) = user {
            self.refuse_while_in_use(user)?;
            self.remove_account(user.uid)?;
        }
        files::give_top(&tree, user, hub)?;
        self.move_step(MoveStep::HandOverIdFreed);
        // `spaces/<space>`, root's and now empty, goes too: nothing of the
        // space is left here. `prepare_space` and `take_space` make it.
        let data = self.data_root()?;
        if let Ok(spaces) = files::open_dir(&data, OsStr::new("spaces")) {
            let _ = files::remove_empty_dir(&spaces, OsStr::new(&name));
        }
        Ok(reply)
    }

    /// Once the data has been renamed into the space's directory (by this
    /// call, or by an earlier one whose walk has not ended), a take never
    /// answers `refused`: what stops it is `failed`, and a repeat finishes
    /// it (C121(6)).
    fn take_space(&self, space: SpaceId, stop: &dyn Fn() -> bool) -> Done<Reply> {
        let renamed = std::cell::Cell::new(false);
        self.take(space, stop, &renamed)
            .map_err(|refusal| after_rename(refusal, renamed.get(), "take"))
    }

    fn take(
        &self,
        space: SpaceId,
        stop: &dyn Fn() -> bool,
        renamed: &std::cell::Cell<bool>,
    ) -> Done<Reply> {
        let _taken = self.moving(space)?;
        let name = space.to_string();
        let hub = self.policy.hub;
        let reply = Reply::Path {
            path: self.policy.layout.space_data(space),
        };
        // Whether there is a neutral form to take, and its tree checked
        // before anything changes: a refused tree stays the Hub's, where
        // it was. Nothing is made while it is looked for.
        let neutral = {
            let _guard = self.lock()?;
            let data = self.data_root()?;
            let moving = match files::open_dir(&data, OsStr::new("moving")) {
                Ok(moving) => {
                    self.hub_owned(&moving, "the directory `moving`")?;
                    Some(moving)
                }
                Err(FileError::NotFound(_)) => None,
                Err(e) => return Err(e.into()),
            };
            match moving.map(|moving| files::open_dir(&moving, OsStr::new(&name))) {
                Some(Ok(tree)) => {
                    if self
                        .mover_of(&tree, "the neutral form of the space")?
                        .is_some()
                    {
                        return Err(Refusal::refused(
                            "the neutral form of the space does not belong to the Hub's user; \
                             it was not handed over",
                        ));
                    }
                    Some(tree)
                }
                None | Some(Err(FileError::NotFound(_))) => None,
                Some(Err(e)) => return Err(e.into()),
            }
        };
        if let Some(tree) = &neutral {
            // The user is not known yet: only the Hub's entries pass.
            files::give_space_tree(tree, None, hub, false, stop)?;
        }
        let (tree, user) = {
            let _guard = self.lock()?;
            let data = self.data_root()?;
            match neutral {
                Some(tree) => {
                    let spaces = files::ensure_dir(&data, OsStr::new("spaces"), hub, 0o700)?;
                    let home = files::ensure_dir(&spaces, OsStr::new(&name), Self::ROOT, 0o755)?;
                    Self::root_owned(&home)?;
                    let existing = match files::open_dir(&home, OsStr::new("data")) {
                        Ok(dir) => Some(dir),
                        Err(FileError::NotFound(_)) => None,
                        Err(e) => return Err(e.into()),
                    };
                    let moving = self.moving_dir(&data)?;
                    let again = files::open_dir(&moving, OsStr::new(&name))?;
                    if !Self::same_dir(&again, &tree)? {
                        return Err(Refusal::refused(
                            "the neutral form of the space was replaced meanwhile",
                        ));
                    }
                    // The data directory here must be absent or empty; an
                    // empty one keeps its user.
                    let user = match existing {
                        Some(dir) => {
                            let user = self.user_of(&dir, "the space's data directory")?;
                            self.refuse_while_in_use(user)?;
                            if !files::is_empty(&dir)? {
                                return Err(Refusal::refused(
                                    "the space's data directory here is not empty; a move \
                                     takes data only into an absent or empty one",
                                ));
                            }
                            files::remove_empty_dir(&home, OsStr::new("data"))?;
                            user
                        }
                        None => self.free_id(&data, &name)?,
                    };
                    // The mark goes first, and stays until the walk has
                    // ended: nothing of the space starts on a tree whose top
                    // is not yet the space's (J9).
                    files::replace_with_own_file(&home, OsStr::new(TAKING), b"")?;
                    self.move_step(MoveStep::BeforeTakeRename);
                    if let Err(e) =
                        self.place_new(&moving, OsStr::new(&name), &home, OsStr::new("data"))
                    {
                        files::remove_own_file(&home, OsStr::new(TAKING))?;
                        return Err(e.into());
                    }
                    // The Hub's user can rename what is in `moving` at any
                    // time: what was renamed must be the tree that was
                    // walked, or it goes back (C117(2)). Compared without
                    // opening it, so that a link or a file goes back too
                    // (J7).
                    let walked = files::stat_fd(&tree)?;
                    let same = files::stat_at(&home, OsStr::new("data"))?.is_some_and(|placed| {
                        placed.st_dev == walked.st_dev && placed.st_ino == walked.st_ino
                    });
                    if !same {
                        let back =
                            self.place_new(&home, OsStr::new("data"), &moving, OsStr::new(&name));
                        if back.is_ok() {
                            files::remove_own_file(&home, OsStr::new(TAKING))?;
                        }
                        return Err(match back {
                            Ok(()) => Refusal::refused(
                                "the neutral form of the space was replaced meanwhile; what \
                                 replaced it was put back in `moving`",
                            ),
                            Err(e) => Refusal::failed(format!(
                                "the neutral form of the space was replaced meanwhile, and \
                                 what replaced it cannot be put back in `moving` ({e}); it \
                                 is the space's data directory now, the Hub's user's, and \
                                 must be removed by the operator"
                            )),
                        });
                    }
                    renamed.set(true);
                    // The top first, under this lock: the id is the
                    // space's from now on, and a second call finds it.
                    files::give_top(&tree, Some(hub), user)?;
                    (tree, user)
                }
                None => {
                    let not_found = || {
                        Refusal::new(
                            HelperErrorCode::NotFound,
                            format!("nothing of space {space} is handed over to take"),
                        )
                    };
                    let Some(home) = self.space_home(&data, space)? else {
                        return Err(not_found());
                    };
                    let dir = match files::open_dir(&home, OsStr::new("data")) {
                        Ok(dir) => dir,
                        Err(FileError::NotFound(_)) => return Err(not_found()),
                        Err(e) => return Err(e.into()),
                    };
                    // Taken before, or interrupted: finish or confirm it.
                    // Interrupted (the mark is there): the data was renamed
                    // by an earlier call.
                    if files::stat_at(&home, OsStr::new(TAKING))?.is_some() {
                        renamed.set(true);
                    }
                    let user = match self.mover_of(&dir, "the space's data directory")? {
                        Some(user) => user,
                        None => self.free_id(&data, &name)?,
                    };
                    self.refuse_while_in_use(user)?;
                    files::give_top(&dir, Some(hub), user)?;
                    (dir, user)
                }
            }
        };
        files::give_space_tree(&tree, Some(hub), user, true, stop)?;
        // The walk has ended: the tree is the space's.
        let _guard = self.lock()?;
        let data = self.data_root()?;
        if let Some(home) = self.space_home(&data, space)? {
            files::remove_own_file(&home, OsStr::new(TAKING))?;
        }
        Ok(reply)
    }
}

/// The refusal for an arming that did not happen: a unit that is busy is
/// asked again in the Hub's next round (C154(2)).
fn arm_refusal(unit: &str, error: crate::deadline::ArmError) -> Refusal {
    match error {
        crate::deadline::ArmError::Busy(message) => Refusal::new(HelperErrorCode::Busy, message),
        crate::deadline::ArmError::Failed(message) => Refusal::new(
            HelperErrorCode::Failed,
            format!("the deadline of `{unit}` was not armed: {message}"),
        ),
    }
}

/// The directory `wanted`, if `program` is its `bin/<name>`: `program` is
/// opened as it is configured, following links, and must be the very file
/// that `wanted` has there without one.
fn open_installation(program: &Path, name: &str, wanted: &Path) -> Option<OwnedFd> {
    use rustix::fs::{Mode, OFlags};
    let program = rustix::fs::open(program, OFlags::PATH | OFlags::CLOEXEC, Mode::empty()).ok()?;
    if files::real_path(&program).ok()? != wanted.join("bin").join(name) {
        return None;
    }
    let dir = files::open_root(wanted).ok()?;
    let bin = files::open_dir(&dir, OsStr::new("bin")).ok()?;
    let (found, opened) = (
        files::stat_at(&bin, OsStr::new(name)).ok()??,
        files::stat_fd(&program).ok()?,
    );
    let same = (found.st_dev, found.st_ino) == (opened.st_dev, opened.st_ino)
        && found.st_mode & 0o170_000 == 0o100_000
        && files::real_path(&dir).is_ok_and(|real| real == wanted);
    same.then_some(dir)
}

/// Whether `real` or a directory above it is one of `hubs`, by device and
/// inode, however its name came about (a bind mount).
fn lies_in_or_is(real: &Path, hubs: &[rustix::fs::Stat]) -> bool {
    use std::os::unix::fs::MetadataExt;
    real.ancestors().any(|dir| {
        std::fs::metadata(dir).is_ok_and(|meta| {
            hubs.iter()
                .any(|h| h.st_dev == meta.dev() && h.st_ino == meta.ino())
        })
    })
}

/// A Rust build never reads a `.cargo` directory of the build's own: Cargo
/// would take its configuration (a `rustc-wrapper`, a `runner`, flags) from
/// there, and a wrapper is a program the build runs before the sandbox
/// limits what it does with the sources. Looks, without following a link,
/// through the scratch directory's own handle, and refuses when
/// `project/.cargo`, `home/.cargo` or `.cargo` of the scratch exists, of any
/// type, and when `cargo-home` is not a plain directory or its `config.toml`
/// or `config` is a link or anything but a regular file. Called before the
/// Rust units start.
pub(crate) fn check_no_cargo_config(scratch: impl AsFd) -> Result<(), Refusal> {
    let refuse = |place: &str| {
        Refusal::refused(format!(
            "the build's directory holds `{place}.cargo`, which Cargo would read as \
             configuration; the Hub never puts one there"
        ))
    };
    let name = OsStr::new(".cargo");
    if files::stat_at(&scratch, name)?.is_some() {
        return Err(refuse(""));
    }
    // The Hub's own configuration is read from `cargo-home`: a directory
    // of its own, and files the Hub wrote, never links.
    if let Some(stat) = files::stat_at(&scratch, OsStr::new("cargo-home"))? {
        if stat.st_mode & 0o170_000 != 0o040_000 {
            return Err(Refusal::refused(
                "`cargo-home` in the build's directory is not a plain directory",
            ));
        }
        let home = files::open_beneath(&scratch, Path::new("cargo-home"))?;
        for file in ["config.toml", "config"] {
            if let Some(stat) = files::stat_at(&home, OsStr::new(file))?
                && stat.st_mode & 0o170_000 != 0o100_000
            {
                return Err(Refusal::refused(format!(
                    "`cargo-home/{file}` in the build's directory is not a regular file"
                )));
            }
        }
    }
    for place in ["project", "home"] {
        let dir = match files::open_beneath(&scratch, Path::new(place)) {
            Ok(dir) => dir,
            Err(FileError::NotFound(_)) => continue,
            Err(e) => return Err(e.into()),
        };
        if files::stat_at(&dir, name)?.is_some() {
            return Err(refuse(&format!("{place}/")));
        }
    }
    Ok(())
}

/// Whether `file` can be the token of a registry: a regular file that is
/// not a link, root's, and readable by root alone. The problem is told in
/// words, naming the file.
fn check_token_file(file: &Path, dirs_from: &Path) -> std::result::Result<(), String> {
    use rustix::fs::{FileType, Mode, OFlags};
    let fd = rustix::fs::open(
        file,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| match e {
        rustix::io::Errno::LOOP => format!("the token file {} is a link", file.display()),
        rustix::io::Errno::NOENT => format!("the token file {} does not exist", file.display()),
        e => format!("cannot open the token file {}: {e}", file.display()),
    })?;
    let stat = files::stat_fd(&fd).map_err(|e| e.to_string())?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(format!(
            "the token file {} is not a regular file",
            file.display()
        ));
    }
    if stat.st_uid != 0 {
        return Err(format!(
            "the token file {} is not owned by root",
            file.display()
        ));
    }
    if stat.st_mode & 0o7777 != 0o600 {
        return Err(format!(
            "the token file {} must have mode 0600, and has {:04o}",
            file.display(),
            stat.st_mode & 0o7777
        ));
    }
    // Every directory above it is root's and cannot be written by the
    // group or others, as `sshd` asks of a key's directories: otherwise
    // the file could be replaced between this check and its reading.
    // The path is walked as it is configured, and a link in it is refused:
    // a user who owns a directory could point it somewhere else later.
    for dir in file
        .ancestors()
        .skip(1)
        .filter(|d| d.starts_with(dirs_from))
    {
        let meta = std::fs::symlink_metadata(dir)
            .map_err(|e| format!("cannot look at the directory {}: {e}", dir.display()))?;
        if meta.is_symlink() {
            return Err(format!(
                "the directory {} above the token file is a link",
                dir.display()
            ));
        }
        if !meta.is_dir() {
            return Err(format!("{} is not a directory", dir.display()));
        }
        if std::os::unix::fs::MetadataExt::uid(&meta) != 0 {
            return Err(format!(
                "the directory {} above the token file is not owned by root",
                dir.display()
            ));
        }
        if std::os::unix::fs::MetadataExt::mode(&meta) & 0o022 != 0 {
            return Err(format!(
                "the directory {} above the token file can be written by its group or by others",
                dir.display()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod arm_refusal_tests {

    #[test]
    fn a_token_file_that_is_not_roots_alone_is_refused() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("corp.token");
        std::fs::write(&token, "secret\n").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let owner = files::stat_fd(files::open_root(dir.path()).unwrap())
            .unwrap()
            .st_uid;
        if owner == 0 {
            check_token_file(&token, dir.path()).unwrap();
        }
        for mode in [0o640, 0o604, 0o660, 0o400, 0o700] {
            std::fs::set_permissions(&token, std::fs::Permissions::from_mode(mode)).unwrap();
            let why = check_token_file(&token, dir.path()).unwrap_err();
            assert!(
                why.contains("corp.token") && why.contains("0600"),
                "{mode:o}: {why}"
            );
        }
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        // Another owner.
        if owner == 0 {
            std::os::unix::fs::chown(&token, Some(12345), None).unwrap();
            let why = check_token_file(&token, dir.path()).unwrap_err();
            assert!(why.contains("corp.token") && why.contains("root"), "{why}");
            std::os::unix::fs::chown(&token, Some(0), None).unwrap();
        } else {
            let why = check_token_file(&token, dir.path()).unwrap_err();
            assert!(why.contains("root"), "{why}");
        }
        // A link, a directory and a missing file.
        let link = dir.path().join("link.token");
        symlink(&token, &link).unwrap();
        assert!(
            check_token_file(&link, dir.path())
                .unwrap_err()
                .contains("link.token")
        );
        assert!(check_token_file(dir.path(), dir.path()).is_err());
        assert!(
            check_token_file(&dir.path().join("none"), dir.path())
                .unwrap_err()
                .contains("none")
        );
    }

    #[test]
    fn the_directories_above_a_token_file_must_be_roots_and_closed() {
        use std::os::unix::fs::PermissionsExt;
        let top = tempfile::tempdir().unwrap();
        let inner = top.path().join("conf");
        std::fs::create_dir(&inner).unwrap();
        let token = inner.join("corp.token");
        std::fs::write(&token, "secret\n").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mode = |dir: &Path, m: u32| {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(m)).unwrap()
        };
        mode(top.path(), 0o755);
        mode(&inner, 0o755);
        let root = files::stat_fd(files::open_root(top.path()).unwrap())
            .unwrap()
            .st_uid
            == 0;
        if root {
            check_token_file(&token, top.path()).unwrap();
        }
        for (dir, m) in [
            (inner.as_path(), 0o775),
            (inner.as_path(), 0o757),
            (top.path(), 0o777),
        ] {
            mode(dir, m);
            let why = check_token_file(&token, top.path()).unwrap_err();
            assert!(
                why.contains(&dir.display().to_string()) && why.contains("written"),
                "{m:o}: {why}"
            );
            mode(dir, 0o755);
        }
        if root {
            std::os::unix::fs::chown(&inner, Some(12345), None).unwrap();
            let why = check_token_file(&token, top.path()).unwrap_err();
            assert!(
                why.contains("conf") && why.contains("not owned by root"),
                "{why}"
            );
            std::os::unix::fs::chown(&inner, Some(0), None).unwrap();
            // The directories above where the check starts are not looked at.
            mode(top.path(), 0o777);
            check_token_file(&token, &inner).unwrap();
        }
        mode(top.path(), 0o700);
    }

    #[test]
    fn a_linked_directory_on_the_way_to_a_token_file_is_refused() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let top = tempfile::tempdir().unwrap();
        let real = top.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        let token = real.join("corp.token");
        std::fs::write(&token, "secret\n").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(top.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = top.path().join("link");
        symlink(&real, &link).unwrap();
        let why = check_token_file(&link.join("corp.token"), top.path()).unwrap_err();
        assert!(why.contains("link") && why.contains("is a link"), "{why}");
        // In the middle of a longer path as well.
        std::fs::create_dir(real.join("deep")).unwrap();
        std::fs::set_permissions(real.join("deep"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        std::fs::write(real.join("deep/corp.token"), "s\n").unwrap();
        std::fs::set_permissions(
            real.join("deep/corp.token"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let why = check_token_file(&link.join("deep/corp.token"), top.path()).unwrap_err();
        assert!(why.contains("is a link"), "{why}");
    }

    #[test]
    fn a_rust_build_is_refused_when_the_scratch_holds_a_cargo_directory() {
        use std::os::unix::fs::symlink;
        let scratch = tempfile::tempdir().unwrap();
        for place in ["project", "home"] {
            std::fs::create_dir(scratch.path().join(place)).unwrap();
        }
        let check = || check_no_cargo_config(files::open_root(scratch.path()).unwrap());
        assert!(check().is_ok());
        // Of any type: a directory, a file and a link, in each of the three places.
        for place in ["", "project/", "home/"] {
            let path = scratch.path().join(format!("{place}.cargo"));
            std::fs::create_dir(&path).unwrap();
            assert!(check().is_err(), "{place} directory");
            std::fs::remove_dir(&path).unwrap();
            std::fs::write(&path, "").unwrap();
            assert!(check().is_err(), "{place} file");
            std::fs::remove_file(&path).unwrap();
            symlink("/nonexistent", &path).unwrap();
            assert!(check().is_err(), "{place} link");
            std::fs::remove_file(&path).unwrap();
            assert!(check().is_ok());
        }
        // `cargo-home`: a directory, with regular files or none.
        let home = scratch.path().join("cargo-home");
        symlink("/nonexistent", &home).unwrap();
        assert!(check().is_err(), "cargo-home link");
        std::fs::remove_file(&home).unwrap();
        std::fs::create_dir(&home).unwrap();
        assert!(check().is_ok());
        std::fs::write(home.join("config.toml"), "").unwrap();
        assert!(check().is_ok());
        for name in ["config.toml", "config"] {
            let file = home.join(name);
            let _ = std::fs::remove_file(&file);
            symlink("/etc/passwd", &file).unwrap();
            assert!(check().is_err(), "{name} link");
            std::fs::remove_file(&file).unwrap();
        }
    }

    use super::*;
    use crate::deadline::ArmError;

    #[test]
    fn a_directory_that_is_or_lies_in_a_hub_directory_is_told_by_its_numbers() {
        let top = tempfile::tempdir().unwrap();
        let inner = top.path().join("a/b");
        std::fs::create_dir_all(&inner).unwrap();
        let hub = |path: &Path| files::stat_fd(files::open_root(path).unwrap()).unwrap();
        assert!(lies_in_or_is(&inner, &[hub(top.path())]));
        assert!(lies_in_or_is(&inner, &[hub(&inner)]));
        assert!(!lies_in_or_is(top.path(), &[hub(&inner)]));
    }

    #[test]
    fn a_busy_unit_is_answered_busy_and_a_failed_arming_failed() {
        let busy = arm_refusal("openseat-r-1.service", ArmError::Busy("later".into()));
        assert_eq!(busy.code, HelperErrorCode::Busy);
        assert_eq!(busy.message, "later");
        let failed = arm_refusal("openseat-r-1.service", ArmError::Failed("no".into()));
        assert_eq!(failed.code, HelperErrorCode::Failed);
        assert!(failed.message.contains("openseat-r-1.service") && failed.message.contains("no"));
    }
}
