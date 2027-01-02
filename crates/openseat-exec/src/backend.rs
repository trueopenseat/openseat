//! The execution backend: the only way the rest of the Hub starts, stops,
//! lists and reaches instances, and builds environments.

use crate::env::{EnvBuilder, ResolveRequest, Resolved};
use crate::logs::LogStream;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::helper_protocol::ProbeCheck;
use openseat_types::id::{BuildId, InstanceId, RunId, SpaceId, VolumeId};
use openseat_types::plan::{EnvironmentPlan, Readiness};
use openseat_types::spec::{InstanceMetadata, InstanceSpec, RunFinished, RunSpec, RunStatus};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};

/// A duplex byte stream to an instance's listener (C21). A kind on the
/// Hub's host gives its `UnixStream`; a remote kind gives a relayed stream
/// that is no socket at all.
pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin + fmt::Debug {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin + fmt::Debug> Stream for T {}

/// The one stream type of `connect`, in the typed and the erased interface
/// (C21).
pub type BoxStream = Box<dyn Stream>;

/// Boxes a stream.
pub fn boxed<S: Stream + 'static>(stream: S) -> BoxStream {
    Box::new(stream)
}

/// A protection a backend may provide. The meanings are those of the core
/// specification, section 8.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protection {
    FsIsolation,
    DistinctIdentity,
    ResourceLimits,
    PeerIsolation,
    NetworkPolicy,
    SurvivesHubRestart,
}

impl Protection {
    pub const ALL: [Protection; 6] = [
        Protection::FsIsolation,
        Protection::DistinctIdentity,
        Protection::ResourceLimits,
        Protection::PeerIsolation,
        Protection::NetworkPolicy,
        Protection::SurvivesHubRestart,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Protection::FsIsolation => "fs_isolation",
            Protection::DistinctIdentity => "distinct_identity",
            Protection::ResourceLimits => "resource_limits",
            Protection::PeerIsolation => "peer_isolation",
            Protection::NetworkPolicy => "network_policy",
            Protection::SurvivesHubRestart => "survives_hub_restart",
        }
    }
}

impl fmt::Display for Protection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How the runs' column begins where it reuses the instances' attempts
/// (C139(2)); what follows says why a run does not differ there.
pub const REUSED_FOR_RUNS: &str = "the instances' attempts, reused by name";

/// The reason of a runs' column read from a record made before runs had a
/// column of their own (C139(2), (5)).
pub const RUNS_NOT_RECORDED: &str =
    "recorded before runs had a column of their own; established at the next probe";

/// How a backend knows whether a protection is in effect.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Established {
    /// A test attempted the forbidden action and it was refused.
    Tested,
    /// Follows from a fact about the backend, stated in `from`.
    Derived { from: String },
    /// In effect with a stated limit. Does not meet a requirement.
    Partial { limit: String },
    /// Not in effect: an attempt that succeeded shows it.
    Missing { reason: String },
    /// Not established yet: not probed, the probe could not be run, or it
    /// left the protection undecided. Neither present nor missing: it meets
    /// no requirement, and it never makes a backend unprotected.
    Pending { reason: String },
}

impl Established {
    /// Whether this meets a requirement for the protection.
    pub fn is_present(&self) -> bool {
        matches!(self, Established::Tested | Established::Derived { .. })
    }

    pub fn missing(reason: impl Into<String>) -> Self {
        Established::Missing {
            reason: reason.into(),
        }
    }

    pub fn pending(reason: impl Into<String>) -> Self {
        Established::Pending {
            reason: reason.into(),
        }
    }

    /// The runs' column taken from the instances' attempts, reused by name
    /// (C139(2)): `Tested` becomes `Derived` from `why` (the attempts were
    /// made shaped as an instance, and a run does not differ there);
    /// anything else is kept as it is.
    pub fn reused_for_runs(&self, why: &str) -> Self {
        match self {
            Established::Tested => Established::Derived {
                from: format!("{REUSED_FOR_RUNS}: {why}"),
            },
            other => other.clone(),
        }
    }

    /// The runs' column of a record made before runs had one (C139(2),
    /// (5)).
    pub fn runs_not_recorded() -> Self {
        Established::pending(RUNS_NOT_RECORDED)
    }

    /// Whether this was established as not, or not wholly, in effect.
    /// `Pending` is not: nothing was seen.
    pub fn is_missing_or_partial(&self) -> bool {
        matches!(
            self,
            Established::Missing { .. } | Established::Partial { .. }
        )
    }
}

/// The state of one protection, separately for instances, for builds and
/// for runs (C139(2)): each column gates its own work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectionReport {
    pub protection: Protection,
    pub instances: Established,
    pub builds: Established,
    /// A record made before runs had a column of their own has none: it is
    /// read as far as it goes, its runs' column `Pending` (C139(5)), and a
    /// kind establishes it again.
    #[serde(default = "Established::runs_not_recorded")]
    pub runs: Established,
}

impl ProtectionReport {
    /// The column of `work`.
    pub fn of(&self, work: Work) -> &Established {
        match work {
            Work::Instances => &self.instances,
            Work::Builds => &self.builds,
            Work::Runs => &self.runs,
        }
    }

    /// The column of `work`, to change.
    pub fn of_mut(&mut self, work: Work) -> &mut Established {
        match work {
            Work::Instances => &mut self.instances,
            Work::Builds => &mut self.builds,
            Work::Runs => &mut self.runs,
        }
    }

    /// Every column, in the order instances, builds, runs.
    pub fn columns(&self) -> [&Established; 3] {
        [&self.instances, &self.builds, &self.runs]
    }
}

/// The work a column of the protections gates (C139(2)).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Work {
    Instances,
    Builds,
    Runs,
}

impl Work {
    pub const ALL: [Work; 3] = [Work::Instances, Work::Builds, Work::Runs];

    pub const fn as_str(self) -> &'static str {
        match self {
            Work::Instances => "instances",
            Work::Builds => "builds",
            Work::Runs => "runs",
        }
    }
}

impl fmt::Display for Work {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How an instance listens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListenMode {
    Unix,
    /// Over TCP. No kind may declare it in this stage.
    Tcp,
}

/// Where a backend runs what it starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Location {
    /// On the Hub's own host.
    #[default]
    Node,
    /// On a service reached over the network. Refused in this stage.
    Remote,
}

/// Where bundles, environments and space data live for a backend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Storage {
    /// Directories on the Hub's host.
    #[default]
    Path,
    /// Storage the backend mounts. Refused in this stage.
    Volume,
}

/// How an instance's output is read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Output {
    /// From a file the backend writes.
    #[default]
    File,
    /// From a stream the backend serves.
    Stream,
}

/// Who does the work on files owned by a space: making its directories,
/// finishing builds and runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileWork {
    /// The kind's privileged part, as the helper does.
    #[default]
    Backend,
    /// Something inside what the kind starts.
    Workload,
}

/// What a backend's instances are counted against.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capacity {
    /// The host's limits, shared by every such backend of the Hub.
    #[default]
    Host,
    /// Limits of the backend's own entry.
    Own,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// What a backend declares about itself. The rest of the Hub reads this and
/// never asks which kind a backend is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    /// The kind's name, for display only.
    pub kind: String,
    /// One entry for each of the six protections.
    pub protections: Vec<ProtectionReport>,
    pub listen_modes: Vec<ListenMode>,
    /// A standing warning to show wherever the backend's state is shown.
    /// Set by a backend that must not be used for real work.
    pub warning: Option<String>,
    /// What an operator should know about the backend although it may be
    /// used: what was not verified anywhere. Shown with the warnings at
    /// start, in `check` and in `admin status`, not on every page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default)]
    pub location: Location,
    #[serde(default)]
    pub storage: Storage,
    #[serde(default)]
    pub output: Output,
    #[serde(default)]
    pub file_work: FileWork,
    #[serde(default)]
    pub capacity: Capacity,
    /// The kind stops a run at a deadline that the Hub moves (C91):
    /// `move_run_deadline` does something. A run on a kind without it
    /// has no deadline and is never stopped by one (C79).
    #[serde(default)]
    pub moving_deadline: bool,
    /// What content runs on: empty for the host itself, or the images.
    #[serde(default)]
    pub platforms: Vec<String>,
    /// The memory, in bytes, that each instance, build and run of the
    /// backend takes beside the limit of its spec, and that is counted
    /// with it against the backend's memory (stage 6, C50: the agent's
    /// container in every pod). Zero for a kind that adds nothing.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub instance_memory: u64,
    /// The backend exists for tests and says so wherever it is shown. No
    /// default: a record that does not say is not read as production.
    pub testing_only: bool,
}

impl Capabilities {
    /// A declaration with every protection in the same state.
    pub fn uniform(kind: &str, state: &Established) -> Self {
        Self {
            kind: kind.to_owned(),
            protections: Protection::ALL
                .into_iter()
                .map(|protection| ProtectionReport {
                    protection,
                    instances: state.clone(),
                    builds: state.clone(),
                    runs: state.clone(),
                })
                .collect(),
            listen_modes: vec![ListenMode::Unix],
            warning: None,
            note: None,
            location: Location::Node,
            storage: Storage::Path,
            output: Output::File,
            file_work: FileWork::Backend,
            capacity: Capacity::Host,
            moving_deadline: false,
            platforms: Vec::new(),
            instance_memory: 0,
            testing_only: false,
        }
    }

    pub fn report(&self, protection: Protection) -> Option<&ProtectionReport> {
        self.protections.iter().find(|r| r.protection == protection)
    }

    /// Whether the protection is in effect for instances.
    pub fn has(&self, protection: Protection) -> bool {
        self.report(protection)
            .is_some_and(|r| r.instances.is_present())
    }

    /// Whether the protection is in effect for builds.
    pub fn has_for_builds(&self, protection: Protection) -> bool {
        self.has_for(protection, Work::Builds)
    }

    /// Whether the protection is in effect for `work` (C139(2)).
    pub fn has_for(&self, protection: Protection, work: Work) -> bool {
        self.report(protection)
            .is_some_and(|r| r.of(work).is_present())
    }

    /// The required protections that are not in effect for instances.
    pub fn missing(&self, required: &[Protection]) -> Vec<Protection> {
        self.missing_for(required, Work::Instances)
    }

    /// The required protections that are not in effect for `work`
    /// (C139(2)).
    pub fn missing_for(&self, required: &[Protection], work: Work) -> Vec<Protection> {
        required
            .iter()
            .copied()
            .filter(|p| !self.has_for(*p, work))
            .collect()
    }

    /// Whether content on the backend can read what the Hub's user reads,
    /// by what was established: `distinct_identity` missing or partial, or
    /// `fs_isolation` missing, for instances or for builds. A protection
    /// still `Pending` never makes a backend unprotected. One the
    /// declaration leaves out counts as `Missing`: nothing says it holds.
    pub fn unprotected(&self) -> bool {
        let left_out = [Protection::DistinctIdentity, Protection::FsIsolation]
            .into_iter()
            .any(|p| self.report(p).is_none());
        left_out
            || self.protections.iter().any(|r| {
                let states = r.columns();
                match r.protection {
                    Protection::DistinctIdentity => {
                        states.iter().any(|s| s.is_missing_or_partial())
                    }
                    Protection::FsIsolation => states
                        .iter()
                        .any(|s| matches!(s, Established::Missing { .. })),
                    _ => false,
                }
            })
    }

    /// The required protections that refuse an instance of a version
    /// already deployed: those established `Missing` or `Partial` for
    /// instances, or left out of the declaration, which counts as
    /// `Missing`. A `Pending` one does not refuse it. `None` when nothing
    /// refuses.
    pub fn refuses_instance(&self, required: &[Protection]) -> Option<Vec<Protection>> {
        let refused: Vec<Protection> = required
            .iter()
            .copied()
            .filter(|p| {
                self.report(*p)
                    .is_none_or(|r| r.instances.is_missing_or_partial())
            })
            .collect();
        (!refused.is_empty()).then_some(refused)
    }

    /// Fails with `isolation.protection_missing`, naming what is missing.
    pub fn require(&self, required: &[Protection]) -> Result<()> {
        let missing = self.missing(required);
        if missing.is_empty() {
            return Ok(());
        }
        let names: Vec<&str> = missing.iter().map(|p| p.as_str()).collect();
        Err(Error::new(
            ErrorCode::IsolationProtectionMissing,
            format!(
                "the `{}` backend cannot provide: {}. Fix the host, or remove these from the \
                 required protections if this is a development machine",
                self.kind,
                names.join(", ")
            ),
        )
        .with_detail(names))
    }
}

/// A handle to an instance of a backend.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InstanceRef {
    pub instance_id: InstanceId,
}

impl InstanceRef {
    pub fn new(instance_id: InstanceId) -> Self {
        Self { instance_id }
    }
}

impl fmt::Display for InstanceRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.instance_id.fmt(f)
    }
}

/// A run a backend was asked to start. A run has an instance id of its
/// own, which names its unit and its runtime directory.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RunRef {
    pub run_id: RunId,
    pub instance_id: InstanceId,
}

impl fmt::Display for RunRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.run_id.fmt(f)
    }
}

/// Why an instance is no longer running.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitReason {
    /// The process ended by itself.
    Exited,
    /// A signal ended it. The number is the signal.
    Signalled(i32),
    /// The kernel ended it for using too much memory.
    OomKilled,
    /// The backend stopped it on request.
    Stopped,
    /// It is gone and nothing recorded how.
    Lost,
}

/// The state of an instance as its backend sees it. Readiness is not part
/// of it: that is what `probe` answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// The process exists and does not listen yet.
    Starting,
    /// The process exists and its listener exists.
    Running,
    Exited {
        code: Option<i32>,
        reason: ExitReason,
    },
}

impl Status {
    pub fn is_exited(&self) -> bool {
        matches!(self, Status::Exited { .. })
    }
}

/// One entry of `list`.
#[derive(Clone, Debug, PartialEq)]
pub struct ListedInstance {
    pub instance: InstanceRef,
    /// `None` when the metadata cannot be read. The Hub stops such an
    /// instance.
    pub metadata: Option<InstanceMetadata>,
    pub status: Status,
}

/// A check made against an instance's listener.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub path: String,
    pub expect_status: Vec<u16>,
    pub timeout: Duration,
}

impl Check {
    /// The timeout of a check whose plan gives none.
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

    pub fn from_readiness(readiness: &Readiness) -> Self {
        match readiness {
            Readiness::HttpGet {
                path,
                expect_status,
                timeout,
                ..
            } => Self {
                path: path.clone(),
                expect_status: expect_status.clone(),
                timeout: timeout.map_or(Self::DEFAULT_TIMEOUT, |t| t.as_std()),
            },
        }
    }

    /// The one warm-up request of a plan.
    pub fn from_warmup(warmup: &openseat_types::plan::Warmup) -> Self {
        Self {
            path: warmup.path.clone(),
            expect_status: warmup.expect_status.clone(),
            timeout: warmup.timeout.map_or(Self::DEFAULT_TIMEOUT, |t| t.as_std()),
        }
    }
}

/// The result of a check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeResult {
    Passed,
    Failed(String),
}

impl ProbeResult {
    pub fn passed(&self) -> bool {
        matches!(self, ProbeResult::Passed)
    }
}

/// The kind of an environment, with the lockfile format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvKind {
    /// `python_uv` from `uv.lock`.
    PythonUvLock,
    /// `python_uv` from `pylock.toml`.
    PythonPylock,
    /// `r_renv` from `renv.lock`.
    RRenv,
    /// `rust_cargo` from `Cargo.lock`.
    RustCargo,
    /// `prebuilt_binary`: a program of the bundle, copied and not built.
    PrebuiltBinary,
    /// `elixir_mix` from `mix.lock`.
    ElixirMix,
}

impl EnvKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            EnvKind::PythonUvLock => "python_uv/uv.lock",
            EnvKind::PythonPylock => "python_uv/pylock.toml",
            EnvKind::RRenv => "r_renv/renv.lock",
            EnvKind::RustCargo => "rust_cargo/Cargo.lock",
            EnvKind::PrebuiltBinary => "prebuilt_binary",
            EnvKind::ElixirMix => "elixir_mix/mix.lock",
        }
    }
}

/// An installed interpreter, as the operator lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interpreter {
    pub version: String,
    pub path: PathBuf,
}

/// What `prepare` builds. Make one with `env::EnvBuilder::plan`, which
/// checks the lockfile and computes the key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvironmentSpec {
    /// The environment key: 64 hexadecimal characters.
    pub key: String,
    pub kind: EnvKind,
    /// The lockfile inside the unpacked bundle. Nothing else of the bundle
    /// is read.
    pub lockfile: PathBuf,
    pub interpreter: Interpreter,
    pub build_id: BuildId,
    /// The space the build is for.
    pub space_id: SpaceId,
    /// Set when the environment is private to its space.
    pub private_space_id: Option<SpaceId>,
    /// Extra commands of the content type's plan, run after the restore
    /// in the same sandbox. Empty for most environments. With steps the
    /// environment is private to the space and to the bundle
    /// (`env::with_steps`).
    pub steps: Vec<openseat_types::plan::PlanStep>,
    /// The unpacked bundle, which the steps may read. `None` without
    /// steps: the restore itself reads the lockfile only.
    pub bundle: Option<PathBuf>,
    /// The image id the environment is built in, on a kind with images
    /// (stage 4.3, C81); part of the key. `None` elsewhere.
    pub image: Option<String>,
    /// Made under the key's lock right before a finished environment of
    /// this key built for another platform is moved aside to be built
    /// again in its place. An error ends the call with it, and nothing is
    /// moved. Required for such a build: without it, the call is refused
    /// and nothing is moved.
    pub before_replacing: Option<ReplaceCheck>,
    /// Made under the key's lock before anything else, by a deployment
    /// that takes the key up (C129(2)): it records that the key is used
    /// again, so that a removal that waits for the lock leaves it alone.
    /// What lies at the key's place is read only after it: a removal that
    /// came first leaves nothing, and the environment is built anew.
    pub taking_up: Option<ReplaceCheck>,
    /// What a Rust build needs besides the lockfile: the selection, the
    /// toolchain and the digest of the sources. `Some` exactly for
    /// `EnvKind::RustCargo`.
    pub rust: Option<crate::env::rust_cargo::RustSpec>,
    /// The uploaded program: the file of `bundle` to copy and what was found
    /// when it was checked. `Some` exactly for `EnvKind::PrebuiltBinary`.
    pub prebuilt: Option<crate::env::prebuilt::PrebuiltSpec>,
    /// What an Elixir build needs besides the lockfile: the toolchain, the
    /// asset tools and the digest of the sources. `Some` exactly for
    /// `EnvKind::ElixirMix`.
    pub elixir: Option<crate::env::elixir_mix::ElixirSpec>,
}

/// How a line of a kind's own report counts in `openseat-hub check`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportLevel {
    /// What was seen or probed, and is as it must be.
    Shown,
    /// What `check` did not probe or cannot verify: said, and no finding.
    NotProbed,
    /// What the operator should know; the check still passes.
    Warning,
    /// What must be fixed: counted as one problem.
    Problem,
}

/// One line of a kind's own report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReportLine {
    pub level: ReportLevel,
    pub text: String,
}

/// One part of a kind's own report: a title and its lines.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReportSection {
    pub title: String,
    pub lines: Vec<ReportLine>,
}

impl ReportSection {
    pub fn new(title: impl Into<String>) -> ReportSection {
        ReportSection {
            title: title.into(),
            lines: Vec::new(),
        }
    }

    fn line(&mut self, level: ReportLevel, text: impl Into<String>) {
        self.lines.push(ReportLine {
            level,
            text: text.into(),
        });
    }

    pub fn shown(&mut self, text: impl Into<String>) {
        self.line(ReportLevel::Shown, text);
    }

    pub fn not_probed(&mut self, text: impl Into<String>) {
        self.line(ReportLevel::NotProbed, text);
    }

    pub fn warning(&mut self, text: impl Into<String>) {
        self.line(ReportLevel::Warning, text);
    }

    pub fn problem(&mut self, text: impl Into<String>) {
        self.line(ReportLevel::Problem, text);
    }
}

/// A mount of the shared volume as a pod's agent reported it, for the
/// Hub to judge as it judges its own mount (stage 6, C29).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeenMount {
    /// Which pod reported it, and the node it ran on where known.
    pub seen_by: String,
    pub fs_type: String,
    /// The options of the mount and of the file system, as the mount
    /// table writes them.
    pub options: String,
    pub super_options: String,
}

/// A persistent volume behind a claim of the shared volume, as the
/// cluster names it: what the operator set for the mounts (C54).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersistentVolumeSeen {
    /// The claim, as `<namespace>/<name>`.
    pub claim: String,
    /// The persistent volume's name.
    pub volume: String,
    /// Its `mountOptions`, in order.
    pub options: Vec<String>,
}

/// What the operator set for the shared volume of a backend of pods, and
/// whether this run showed the rules of a content pod that make a set-id
/// file and a device node on the volume of no use in it (C72 (9)): a
/// container runtime may leave `nosuid` and `nodev` out of the mount it
/// makes in a container, whatever the persistent volume names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OperatorVolume {
    /// The persistent volume behind the content namespace's claim, or why
    /// it was not read.
    pub content: std::result::Result<PersistentVolumeSeen, String>,
    /// The persistent volume behind the Hub's own claim, or why it was
    /// not read.
    pub hub: std::result::Result<PersistentVolumeSeen, String>,
    /// That a content pod can gain no privilege (`no_new_privs`) and add
    /// no capability, as this run's admission probes showed; or why that
    /// was not shown.
    pub pod_rules: std::result::Result<(), String>,
}

/// What a kind says to `openseat-hub check` beside its protections, its
/// attempts and its images (stage 6, piece 6.1-F). Nothing in it is
/// stored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KindReport {
    pub sections: Vec<ReportSection>,
    /// The attempts, by name, that a section tells as not probed because
    /// the cluster cannot be asked them: they are no finding, and `check`
    /// does not count them as attempts that were not made.
    pub set_aside: Vec<String>,
    /// The shared volume's mounts as the probe pods saw them.
    pub mounts: Vec<SeenMount>,
    /// Who made the attempts, for the sentence that counts them ("the
    /// Hub, with dry runs and probe pods,"); empty for the wording of a
    /// kind whose helper probes.
    pub attempts_made_by: String,
    /// What the operator set for the shared volume, for a kind whose
    /// pods mount it.
    pub operator_volume: Option<OperatorVolume>,
}

/// A configured image as a kind with images found it (stage 4.3, C81):
/// the reference resolved to an id, and what its self-test reported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundImage {
    /// The configured name (`[[images]] name`).
    pub name: String,
    /// The configured reference.
    pub reference: String,
    /// The id the reference resolves to; `None` when the runtime has no
    /// such image (`backend.image_missing`).
    pub id: Option<String>,
    /// The image's distribution and architecture, from its self-test.
    pub platform: Option<crate::env::Platform>,
    pub state: openseat_types::api::images::ImageState,
    /// Why it is unusable.
    pub reason: Option<String>,
    /// The interpreters, tools and `r_platform` of the id: as configured
    /// when the kind first saw the id (C81, C138(4)), which the Hub records
    /// when it first sees the id.
    pub interpreters: openseat_types::config::InterpretersConfig,
    pub tools: std::collections::BTreeMap<String, PathBuf>,
    pub r_platform: Option<String>,
    /// The self-test could not run, so nothing is decided: the image is not
    /// chosen now, and the Hub records nothing of it (C138(4)).
    pub undecided: bool,
    /// What the operator should know: the configuration now says
    /// otherwise than the id's record (C138(4)).
    pub notes: Vec<String>,
    /// What of the entry cannot be used while the image can: a Rust
    /// toolchain that fails does not take the image's Python away (RS10).
    pub problems: Vec<String>,
    /// Whether the id was examined (it has a verdict). A listing that
    /// starts no container (`images_listed`, C141(4)) shows an id not yet
    /// examined with `false`, `undecided` and why.
    pub examined: bool,
}

/// What a plan on an image needs of it (stage 4.3): its id, which enters
/// the environment's key, and the interpreters and tools recorded for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageUse {
    /// The backend whose host has the image (C125(8)): an image is a
    /// backend's own, and a plan on it for a space on another backend is
    /// refused.
    pub backend: String,
    pub id: String,
    pub platform: crate::env::Platform,
    pub interpreters: openseat_types::config::InterpretersConfig,
    pub tools: std::collections::BTreeMap<String, PathBuf>,
    pub r_platform: Option<String>,
    /// What the image has for programs (RS10). The backend fills it in from
    /// what it knows of the id, never the caller; `None`: it was not examined,
    /// or the kind has no such examination.
    pub programs: Option<Arc<crate::podman::programs::ImagePrograms>>,
}

/// A check that nothing uses an environment that is to be built again in
/// its place ([`EnvironmentSpec::before_replacing`]), and the hold that
/// keeps starts from it ([`EnvironmentHold`]). The builder takes the hold
/// over when it moves the environment aside, and lets it go once the
/// environment at the key's place is finished or the earlier one is back,
/// also when that is done by a task after a cancel.
#[derive(Clone)]
pub struct ReplaceCheck {
    check: Arc<dyn Fn() -> BoxFuture<'static, Result<()>> + Send + Sync>,
    hold: Arc<std::sync::Mutex<Option<EnvironmentHold>>>,
}

impl ReplaceCheck {
    pub fn new(check: impl Fn() -> BoxFuture<'static, Result<()>> + Send + Sync + 'static) -> Self {
        Self {
            check: Arc::new(check),
            hold: Arc::default(),
        }
    }

    /// The same check, carrying `hold` until the builder takes it over.
    #[must_use]
    pub fn holding(self, hold: EnvironmentHold) -> Self {
        *self.hold.lock().unwrap_or_else(|e| e.into_inner()) = Some(hold);
        self
    }

    pub async fn run(&self) -> Result<()> {
        (self.check)().await
    }

    /// The hold: for the builder that moves the environment aside, and
    /// for the caller to let go once the build has returned, when the
    /// builder did not take it (a clone of the spec may outlive the call).
    pub fn take_hold(&self) -> Option<EnvironmentHold> {
        self.hold.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

/// Keeps every start from an environment on this node waiting while it
/// is held ([`crate::Backends::hold_environment`]).
pub struct EnvironmentHold {
    guard: tokio::sync::OwnedRwLockWriteGuard<()>,
    /// Where the hold is kept when the earlier environment cannot be put
    /// back ([`EnvironmentHold::keep_failed`]), with the backend that
    /// puts it right.
    kept_by: Option<(Arc<HeldKey>, Option<String>)>,
}

impl EnvironmentHold {
    /// A hold that nothing keeps after a failure: it goes when dropped.
    #[cfg(test)]
    pub(crate) fn new(guard: tokio::sync::OwnedRwLockWriteGuard<()>) -> Self {
        Self {
            guard,
            kept_by: None,
        }
    }

    /// A hold that a failure to put the earlier environment back leaves in
    /// `held`, for the backend `backend` to put right.
    pub(crate) fn kept_by(
        guard: tokio::sync::OwnedRwLockWriteGuard<()>,
        held: Arc<HeldKey>,
        backend: Option<String>,
    ) -> Self {
        Self {
            guard,
            kept_by: Some((held, backend)),
        }
    }

    /// The earlier environment could not be put back (C129(1)): the hold is
    /// kept, with no time limit, in the key's [`HeldKey`], until the key is
    /// put right or removed. Starts and deployments of the key are refused
    /// meanwhile, with `error`. A hold made without a place to keep it goes.
    pub fn keep_failed(self, error: &Error) {
        if let Some((held, backend)) = self.kept_by {
            held.keep(self.guard, backend, error.clone());
        }
    }

    /// Stores the hold in its [`HeldKey`] before the earlier environment
    /// is put back, with `error` as why until the heal ends (C133(1)): a
    /// heal that is cut off then leaves the key held. The heal's success
    /// lets it go ([`HeldKey::release`]); its failure says why
    /// ([`HeldKey::update`]). A hold made without a place to keep it is
    /// handed back.
    pub fn keep_until_healed(self, error: &Error) -> std::result::Result<Arc<HeldKey>, Self> {
        match self.kept_by {
            Some((held, backend)) => {
                held.healing(self.guard, backend, error.clone());
                Ok(held)
            }
            None => Err(self),
        }
    }
}

impl fmt::Debug for EnvironmentHold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EnvironmentHold")
    }
}

/// The first pause before a key held after a failure is tried again, and
/// the bound its doubling stops at (C129(1)).
pub const HELD_FIRST_PAUSE: Duration = Duration::from_secs(1);
pub const HELD_PAUSE_BOUND: Duration = Duration::from_secs(300);

/// One environment key on this node whose earlier environment could not
/// be put back after a cut-off or failed build in place, or whose note of
/// a build is not understood (C129(1), (3)). Empty while the key is not
/// held.
pub struct HeldKey {
    state: std::sync::Mutex<Option<Held>>,
    first: Duration,
    bound: Duration,
}

impl Default for HeldKey {
    fn default() -> Self {
        Self::with_pauses(HELD_FIRST_PAUSE, HELD_PAUSE_BOUND)
    }
}

struct Held {
    /// The hold itself, when a build in place had one: starts wait no
    /// more for it, they are refused while it is here.
    _guard: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
    failure: HeldFailure,
    next_try: std::time::Instant,
    pause: Duration,
}

/// Why a key is held, since when and on which backend.
#[derive(Clone, Debug)]
pub struct HeldFailure {
    /// The last error.
    pub error: Error,
    /// The first failure, in milliseconds since the epoch.
    pub since: i64,
    /// The backend that puts it right; `None` when it is not known.
    pub backend: Option<String>,
    /// How many times it failed. A heal under way is not counted until it
    /// ends or is cut off (C137(10)).
    pub tries: u64,
    /// A heal of the key is under way: the key is being put back, and is
    /// not tried again until that heal ends (C137(10)).
    pub healing: bool,
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

impl HeldKey {
    /// A key that, once held, is tried again after `first`, then after
    /// pauses that double up to `bound`.
    pub fn with_pauses(first: Duration, bound: Duration) -> Self {
        Self {
            state: std::sync::Mutex::new(None),
            first,
            bound,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Held>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Holds the key after a failure: with the hold of the build in place
    /// when there is one. A key already held keeps its first time.
    pub fn keep(
        &self,
        guard: tokio::sync::OwnedRwLockWriteGuard<()>,
        backend: Option<String>,
        error: Error,
    ) {
        self.failed(Some(guard), backend, error);
    }

    /// Records a failure to put the key right: the first holds the key,
    /// a later one doubles the pause before the next try, up to the bound.
    pub fn failed(
        &self,
        guard: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
        backend: Option<String>,
        error: Error,
    ) {
        let (first, bound) = (self.first, self.bound);
        let mut state = self.lock();
        match state.as_mut() {
            Some(held) => {
                held.pause = (held.pause * 2).min(bound);
                held.next_try = std::time::Instant::now() + held.pause;
                held.failure.error = error;
                held.failure.tries += 1;
                held.failure.healing = false;
                if held.failure.backend.is_none() {
                    held.failure.backend = backend;
                }
                if held._guard.is_none() {
                    held._guard = guard;
                }
            }
            None => {
                *state = Some(Held {
                    _guard: guard,
                    failure: HeldFailure {
                        error,
                        since: now_millis(),
                        backend,
                        tries: 1,
                        healing: false,
                    },
                    next_try: std::time::Instant::now() + first,
                    pause: first,
                });
            }
        }
    }

    /// Holds the key while its first heal runs, with the hold of the build
    /// in place (C133(1), C137(10)): `being` says it is being put back. It
    /// is not a try, and the key is not due for another until the heal
    /// ends ([`HeldKey::release`], [`HeldKey::update`]) or is cut off
    /// ([`HeldKey::cut`]). A key already held keeps its first time and
    /// its tries.
    pub fn healing(
        &self,
        guard: tokio::sync::OwnedRwLockWriteGuard<()>,
        backend: Option<String>,
        being: Error,
    ) {
        let first = self.first;
        let mut state = self.lock();
        match state.as_mut() {
            Some(held) => {
                held.failure.error = being;
                held.failure.healing = true;
                if held.failure.backend.is_none() {
                    held.failure.backend = backend;
                }
                if held._guard.is_none() {
                    held._guard = Some(guard);
                }
            }
            None => {
                *state = Some(Held {
                    _guard: Some(guard),
                    failure: HeldFailure {
                        error: being,
                        since: now_millis(),
                        backend,
                        tries: 0,
                        healing: true,
                    },
                    next_try: std::time::Instant::now() + first,
                    pause: first,
                });
            }
        }
    }

    /// The heal the hold was stored for failed with `error`: a try, and
    /// the next one comes after the pause.
    pub fn update(&self, error: Error) {
        if let Some(held) = self.lock().as_mut() {
            held.failure.error = error;
            Self::ended(held);
        }
    }

    /// The heal the hold was stored for was cut off: a try, and the reason
    /// says so (C137(10)).
    pub fn cut(&self) {
        if let Some(held) = self.lock().as_mut()
            && held.failure.healing
        {
            held.failure.error = Error::new(
                held.failure.error.code,
                "putting back the earlier environment after a build in its place was cut off",
            );
            Self::ended(held);
        }
    }

    fn ended(held: &mut Held) {
        if held.failure.healing {
            held.failure.healing = false;
            held.failure.tries += 1;
            held.next_try = std::time::Instant::now() + held.pause;
        }
    }

    /// Why the key is held; `None` when it is not.
    pub fn failure(&self) -> Option<HeldFailure> {
        self.lock().as_ref().map(|held| held.failure.clone())
    }

    /// Whether the key is held and its pause has passed: it is to be
    /// tried again.
    pub fn due(&self) -> bool {
        self.lock()
            .as_ref()
            .is_some_and(|held| !held.failure.healing && std::time::Instant::now() >= held.next_try)
    }

    /// The key was put right or removed: the hold goes.
    pub fn release(&self) {
        self.lock().take();
    }
}

/// The refusal of a start or a deployment of a held key (C129(1)).
pub fn held_refusal(key: &str, failure: &HeldFailure) -> Error {
    if failure.healing {
        let mut error = Error::new(
            failure.error.code,
            format!(
                "the environment `{key}` is being put back after a build in its place ended \
                 ({}). Nothing starts from it until it is back; `openseat admin status` names \
                 it",
                failure.error.message
            ),
        );
        error.detail = Some(serde_json::json!({ "environment": key }));
        return error;
    }
    let mut error = Error::new(
        failure.error.code,
        format!(
            "the environment `{key}` is being put right: putting back its earlier copy failed \
             ({}), and the Hub tries again. Nothing starts from it until then; `openseat \
             admin status` names it",
            failure.error.message
        ),
    );
    error.detail = Some(serde_json::json!({ "environment": key }));
    error
}

impl fmt::Debug for ReplaceCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ReplaceCheck")
    }
}

/// Two checks are equal when they are the same check.
impl PartialEq for ReplaceCheck {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.check, &other.check)
    }
}

impl Eq for ReplaceCheck {}

/// A finished environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvironmentRef {
    pub key: String,
    pub path: PathBuf,
    /// True when a finished environment with this key existed and nothing
    /// was built.
    pub reused: bool,
}

/// Where the lines of a build go while it runs. Cheap to clone.
#[derive(Clone)]
pub struct LogSink(Arc<dyn Fn(&str) + Send + Sync>);

impl LogSink {
    pub fn new(f: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    /// A sink that drops every line.
    pub fn discard() -> Self {
        Self::new(|_| {})
    }

    /// A sink that collects lines, for tests and short builds.
    pub fn collect() -> (Self, Arc<std::sync::Mutex<Vec<String>>>) {
        let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = Arc::clone(&lines);
        let sink = Self::new(move |line| {
            if let Ok(mut lines) = writer.lock() {
                lines.push(line.to_owned());
            }
        });
        (sink, lines)
    }

    pub fn line(&self, text: &str) {
        (self.0)(text);
    }
}

impl fmt::Debug for LogSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("LogSink")
    }
}

/// What the Hub recorded at a backend's last establishment (C83), as
/// `establish_needed` is told it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastEstablished {
    /// The Hub's version then.
    pub hub_version: String,
    /// The kind's version text then (`kind_version`).
    pub kind_version: String,
    /// What the backend declared then.
    pub capabilities: Capabilities,
}

/// Where a unit's Hub socket goes, and whose connections it takes
/// (stage 2b, S2B-24; stage 6, C22).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubSocketPlace {
    /// A socket on the Hub's host, in a directory of its own.
    Local {
        /// The directory, made by the Hub's user. The unit sees it at the
        /// same path; the Hub binds the socket in it.
        dir: PathBuf,
        /// The user a connecting process must be: the space's user.
        peer_uid: u32,
    },
    /// No directory and no user: a remote kind's unit reaches the Hub
    /// through the connection the Hub opened to it, and the Hub binds
    /// nothing. The Hub's client for the kind takes each stream the unit
    /// opens to the server's entry for a pinned stream, with the instance
    /// that connection is pinned to (C22).
    Relayed,
}

impl HubSocketPlace {
    /// A place on the Hub's host.
    pub fn local(dir: impl Into<PathBuf>, peer_uid: u32) -> Self {
        Self::Local {
            dir: dir.into(),
            peer_uid,
        }
    }

    /// The directory and the user of a local place; `None` for a relayed
    /// one.
    pub fn as_local(&self) -> Option<(&Path, u32)> {
        match self {
            Self::Local { dir, peer_uid } => Some((dir, *peer_uid)),
            Self::Relayed => None,
        }
    }
}

/// The answer to `move_run_deadline` (C151(1)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeadlineSet {
    /// A timer or a file now holds the deadline: the host stops the run
    /// at it.
    Armed,
    /// There is nothing to hold a deadline: the unit or the run's
    /// directory is not there yet, or is gone, or the kind has no moving
    /// deadline. Nothing was armed, and a run must not be recorded as
    /// having a deadline for this answer.
    NotGoing,
}

/// What a backend can do for the volumes of a galaxy (GX-65).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeSupport {
    /// Whether it makes volumes and mounts them.
    pub volumes: bool,
    /// Whether it can set a quota that the file system enforces (GX-29).
    /// The creation of a volume with one can still answer
    /// `volume.quota_unavailable`: only then is a quota really set.
    pub hard_quota: bool,
    /// Why not: why there are no volumes, or else why no hard quota. It can
    /// name paths of the host: for the log and for administrators.
    pub reason: Option<String>,
}

impl VolumeSupport {
    /// No volumes, and why.
    pub fn none(reason: impl Into<String>) -> Self {
        Self {
            volumes: false,
            hard_quota: false,
            reason: Some(reason.into()),
        }
    }
}

/// A volume that a backend made.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MadeVolume {
    /// The group the volume belongs to, for a kind that shares it by one.
    pub group_id: Option<u32>,
    /// The project of its hard quota.
    pub project_id: Option<u32>,
}

/// What a volume holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VolumeUse {
    /// The disk space of everything in it, a file with several names
    /// counted once.
    pub bytes: u64,
    /// Everything in it that is not a directory.
    pub files: u64,
    /// The entries that the volume's group can neither read nor write.
    pub unshared: u64,
    /// Some of them, at most 20, as paths inside the volume.
    pub unshared_paths: Vec<String>,
}

/// The execution backend of the core specification, section 8.
///
/// Every method that names an instance the backend does not know fails with
/// `instance.lost`.
pub trait Backend: Send + Sync + 'static {
    /// What the backend can do and which protections are in effect.
    fn capabilities(&self) -> Capabilities;

    /// Builds an environment, or returns the finished one with the same key.
    fn prepare(
        &self,
        spec: EnvironmentSpec,
        log: LogSink,
    ) -> impl Future<Output = Result<EnvironmentRef>> + Send;

    /// Starts an instance. Returns as soon as the workload exists; it is
    /// not ready yet.
    fn start(&self, spec: InstanceSpec) -> impl Future<Output = Result<InstanceRef>> + Send;

    /// Asks the instance to end, ends it by force after `grace`, and
    /// removes what the backend kept for it except its log. Stopping an
    /// instance that is already gone succeeds.
    fn stop(
        &self,
        instance: &InstanceRef,
        grace: Duration,
    ) -> impl Future<Output = Result<()>> + Send;

    /// Every instance the backend holds, including those started by an
    /// earlier Hub process.
    fn list(&self) -> impl Future<Output = Result<Vec<ListedInstance>>> + Send;

    fn status(&self, instance: &InstanceRef) -> impl Future<Output = Result<Status>> + Send;

    /// Performs a check against the instance's listener.
    fn probe(
        &self,
        instance: &InstanceRef,
        check: &Check,
    ) -> impl Future<Output = ProbeResult> + Send;

    /// A new connection to the instance's listener.
    fn connect(&self, instance: &InstanceRef) -> impl Future<Output = Result<BoxStream>> + Send;

    /// The instance's output from a byte offset. With `follow` the stream
    /// stays open and yields lines as they are written.
    fn logs(
        &self,
        instance: &InstanceRef,
        from_offset: u64,
        follow: bool,
    ) -> impl Future<Output = Result<LogStream>> + Send;

    /// Creates a space's data directory, owned as the backend needs.
    fn prepare_space(&self, space: SpaceId) -> impl Future<Output = Result<PathBuf>> + Send;

    /// Removes a space's data directory. Succeeds when it does not exist.
    fn remove_space(&self, space: SpaceId) -> impl Future<Output = Result<()>> + Send;

    /// Starts one run of a job. The backend makes the run's directories,
    /// the working copy included, and gives the run its time limit. A run
    /// is started once: only a run whose start was answered as the test
    /// of the runtime that was stopped ([`crate::error::test_start_refused`])
    /// is started again, under a new instance id, and the kind then first
    /// removes what that earlier start left, if the Hub has not (C150(1)).
    ///
    /// The error `run.failed` means that nothing was made, the run's
    /// program could not be started at all; any other error may come after
    /// the unit was made, or while it is being made.
    fn start_run(&self, spec: RunSpec) -> impl Future<Output = Result<RunRef>> + Send;

    /// What is known about a run: running, ended and how, never got to
    /// its program, or lost. It can be asked at any time, also by a Hub
    /// that did not start the run.
    ///
    /// An error is one of three kinds. With the code `run.lost` the
    /// backend was reached and its record says that it knows no run under
    /// these ids; a caller that gets that answer again and again gives the
    /// run up. With `isolation.protection_missing` the backend cannot be
    /// reached. Any other error means the backend was reached and could
    /// not find out. The last two say nothing about the run: ask again.
    fn run_status(&self, run: &RunRef) -> impl Future<Output = Result<RunStatus>> + Send;

    /// Whether anything of the run was ever started here, from the
    /// backend's own record of the start: `Some(true)` when the record is
    /// there, `Some(false)` when there is none, `None` when the backend
    /// keeps no such record or cannot read it. A kind whose record says
    /// when it asked its runtime to start the run's unit, as the `podman`
    /// kind's does by a mark written just before that call, answers
    /// `Some(false)` also while the record is there and the mark is not,
    /// whatever was made by then (C153). It does not read the runtime's
    /// state for this. The Hub asks it of a run it found gone or never
    /// started, to say whether a Hub stopped before anything of the run
    /// ran.
    fn run_was_started(&self, run: &RunRef) -> impl Future<Output = Option<bool>> + Send;

    /// Whether the record [`Self::run_was_started`] reads is written
    /// before anything of the run is made, outlasts the Hub and a restart
    /// of the host, and goes only when the run is removed, which the Hub
    /// asks for after it stored the run's end. Of a run that the Hub
    /// stored as running, and of which such a backend answers
    /// `Some(false)`, nothing was started and nothing runs: the next
    /// Hub removes what was made, queues the run again with its attempt,
    /// and does not end it as lost (C151(3), C153). `false` from a kind whose record a restart of the host
    /// removes, or that keeps none. The record is in the Hub's data
    /// directory: a Hub started on another or a restored data directory
    /// finds none, and queues such a run again.
    fn start_record_lasts(&self) -> bool;

    /// Why this backend refuses the runtime of every start from now on:
    /// a refusal its own check made after it was established, such as one
    /// made on a container it had started (C146(4)). It stands until the
    /// check sees a start (C149). `None` while no such refusal stands, and
    /// from a kind whose checks refuse nothing once it is established.
    /// While it is `Some`, the Hub holds the runs of the backend that
    /// wait, except the one it lets through as the test
    /// ([`Self::runtime_test`]). A render of a deployment or of a
    /// rollback is not held: the kind refuses it, and its deployment
    /// fails at once (C149(4)). While the kind's check is untried, as at
    /// a Hub's start, this is `None`: the kind itself lets one start
    /// through at a time and has the others wait for it (C150(3)).
    fn runtime_refusal(&self) -> Option<String>;

    /// Tries again the refusal [`Self::runtime_refusal`] names (C148(2),
    /// C149(1)), without stopping, removing or changing anything that
    /// runs; the Hub asks it at the times it would establish the backend
    /// again. With something of the Hub's running, the check that made the
    /// refusal is made on it, and ends the refusal when it passes. With
    /// nothing running, the refusal stands, and the kind lets one start
    /// through as the test ([`Self::runtime_test`]). An error says why the
    /// refusal still stands. A kind whose checks refuse nothing once it is
    /// established answers at once.
    fn retry_runtime(&self) -> impl Future<Output = Result<()>> + Send;

    /// Whether the kind, while it refuses its runtime, lets the next start
    /// through as the test of the refusal (C149(1)). Only that one start
    /// is made; every other is refused, marked as one that left nothing
    /// started ([`crate::error::refused_for_runtime`]). A test start that
    /// the check sees ends the refusal. One it does not see is stopped,
    /// and answered as not started (an instance, whose container is
    /// removed) or with the mark of a test that was stopped (a run,
    /// [`crate::error::test_start_refused`]). `false` while no refusal
    /// stands.
    fn runtime_test(&self) -> bool;

    /// Ends a run that is still going: asks, then ends it by force after
    /// the grace period. A run that has ended already is left as it is.
    fn stop_run(&self, run: &RunRef, grace: Duration) -> impl Future<Output = Result<()>> + Send;

    /// Called once a run has ended. Answers how it ended and, if
    /// `keep_output` is set and the run exited with code 0, checks the
    /// output tree and hands it to the Hub read-only. The working copy,
    /// and an output that is not kept or not accepted, are removed.
    /// Asking again gives the same answer.
    fn finish_run(
        &self,
        run: &RunRef,
        keep_output: bool,
    ) -> impl Future<Output = Result<RunFinished>> + Send;

    /// Removes everything a run left on the host but its log. The Hub
    /// asks for it once the run's end is in its database and an accepted
    /// output was moved to its place.
    fn remove_run(&self, run: &RunRef) -> impl Future<Output = Result<()>> + Send;

    /// Makes the empty directory of a unit's Hub socket, before the unit
    /// is started, or returns the one there for a unit that is adopted.
    /// The caller binds the socket in it and then starts the unit, which
    /// is given the directory. `stop` and `remove_run` remove it.
    fn hub_socket_dir(
        &self,
        space: SpaceId,
        instance: &InstanceId,
    ) -> impl Future<Output = Result<HubSocketPlace>> + Send;

    /// Removes the directory of a unit's Hub socket. Succeeds when there
    /// is none.
    fn remove_hub_socket_dir(
        &self,
        instance: &InstanceId,
    ) -> impl Future<Output = Result<()>> + Send;

    /// The instance ids that have a Hub socket directory.
    fn hub_socket_dirs(&self) -> impl Future<Output = Result<Vec<InstanceId>>> + Send;

    // No operation has a default: each kind states its own answer, so
    // that one that forgets an operation does not compile (C124(1)).

    /// Whether the space's data directory holds nothing, so that a move
    /// needs no hand-over. Kinds that do not move spaces answer
    /// `Unsupported` ([`crate::error::unsupported`]).
    fn space_data_empty(&self, space: SpaceId) -> impl Future<Output = Result<bool>> + Send;

    /// Gives the space's data directory to the Hub's user, for another
    /// backend to take. Answers `Unsupported` unless the kind moves spaces.
    fn hand_over_space(&self, space: SpaceId) -> impl Future<Output = Result<()>> + Send;

    /// Takes a space's data directory that another backend handed to the
    /// Hub's user, and returns it, owned as this backend needs. Answers
    /// `Unsupported` unless the kind moves spaces.
    fn take_space(&self, space: SpaceId) -> impl Future<Output = Result<PathBuf>> + Send;

    /// What the space's data directory holds, in bytes of its regular
    /// files, when the kind can count it without changing anything and
    /// while the space still runs: the size a move checks free space for
    /// before anything stops (4.3-K, K-15). `None` when the kind cannot
    /// count it, and the move then goes on without the check; `Some(0)`
    /// when there is no data directory. Kinds that do not move spaces
    /// answer `Unsupported`.
    fn space_data_size(&self, space: SpaceId) -> impl Future<Output = Result<Option<u64>>> + Send;

    /// Whether this backend has the room a move of `bytes` of data needs,
    /// in either direction (an undo moves the data back): the copies the
    /// kind makes on the way, in the places it makes them. Answers
    /// `storage.no_space`, naming the place and what it lacks, when not;
    /// checked before anything of the move stops (4.3-K, K-15). Kinds that
    /// make no copy answer `Ok(())`; kinds that do not move spaces answer
    /// `Unsupported`.
    fn room_for_move(&self, bytes: u64) -> impl Future<Output = Result<()>> + Send;

    /// What the error of [`Backend::prepare_space`] or
    /// [`Backend::remove_space`] says where a move asked for the
    /// operation (stage 4, C160(1)). A move also prepares a space and
    /// removes one, and the error becomes a line of the deployment's
    /// log, which the space's owner reads: a kind whose errors name
    /// paths of the host takes them out here, as it does for its own
    /// operations of a move. `asked` names the operation for the Hub's
    /// log. Asked for by a deployment, a run or a deletion that is no
    /// move, the two operations answer as they always did, and this is
    /// not called. It has no default, as no operation has: an
    /// implementation that wraps another states it, and a kind whose
    /// errors name no path of the host gives the error back.
    fn move_refusal(&self, asked: &str, space: SpaceId, error: Error) -> Error;

    /// Establishes which protections are in effect, as the kind does it,
    /// and returns the declarations that follow. A kind that probes
    /// nothing returns its declarations.
    fn establish(&self) -> impl Future<Output = Result<Capabilities>> + Send;

    /// The kind's own periodic clean-up. A kind without one succeeds.
    fn housekeeping(&self) -> impl Future<Output = Result<()>> + Send;

    /// A version text of what the kind drives, for the record of what was
    /// established. Empty for a kind that drives nothing of its own.
    fn kind_version(&self) -> String;

    /// Told what the Hub recorded at the backend's last establishment,
    /// before the Hub's first `establish` (C83): whether that
    /// establishment must probe again. A kind that probes nothing, or that
    /// probes at every establishment, answers `true` and keeps nothing. A
    /// kind that answers `false` takes the recorded declarations as its
    /// own at its next `establish` and launches no probe for them.
    ///
    /// It has no default (C124(1), C134(7)): every kind says its answer.
    fn establish_needed(&self, last: Option<LastEstablished>) -> impl Future<Output = bool> + Send;

    /// The single attempts of the last `establish`, for `check` to list:
    /// a kind that probes its host says what it tried and how each
    /// ended. `None` for a kind that probes nothing, or before a probe.
    fn attempts(&self) -> Option<Vec<ProbeCheck>>;

    /// The configured images as the kind found them (stage 4.3). Empty
    /// for a kind without images.
    fn images(&self) -> impl Future<Output = Result<Vec<FoundImage>>> + Send;

    /// The images as [`Backend::images`] gives them, without starting
    /// anything (C141(4)): an id not examined yet is shown as such. The
    /// default is `images`, for kinds whose look starts nothing.
    fn images_listed(&self) -> impl Future<Output = Result<Vec<FoundImage>>> + Send {
        self.images()
    }

    /// The kind's own notes (of runs, of builds) that cannot be read, each
    /// named with its path and what the operator may do (C139(5)), for
    /// `admin status` and `check`. Empty for a kind that keeps none.
    fn unreadable_notes(&self) -> impl Future<Output = Vec<String>> + Send;

    /// What the kind says to `openseat-hub check` of its own, after an
    /// `establish` (stage 6, piece 6.1-F): what it saw of where it runs,
    /// what it probed beside the protections and what it could not
    /// probe. Nothing for a kind that has no more to say.
    fn check_report(&self) -> impl Future<Output = KindReport> + Send {
        async { KindReport::default() }
    }

    /// Moves the run's deadline to `deadline` on the clock that counts
    /// from boot (C91). `grace` is `cluster.run_grace`. Kinds with no
    /// moving deadline do nothing. Only runs have one for now: the design
    /// sketch names a call for any target, and builds and instances take
    /// it up when they need it. The answer says whether a timer is armed
    /// for the run: only [`DeadlineSet::Armed`] is proof that the host
    /// will stop it (C151(1)). A unit or a run directory that is not
    /// there, yet or any more, is [`DeadlineSet::NotGoing`], and so is a
    /// kind that has no moving deadline.
    fn move_run_deadline(
        &self,
        run: &RunRef,
        deadline: Duration,
        grace: Duration,
    ) -> impl Future<Output = Result<DeadlineSet>> + Send {
        let _ = (run, deadline, grace);
        async { Ok(DeadlineSet::NotGoing) }
    }

    /// As [`Backend::move_run_deadline`], for an instance (stage 5, piece
    /// 5.2d3; C75): the instances of a space that one node holds carry the
    /// moving deadline of runs, so that after the janitor's wait nothing of
    /// the first node is still writing the space's files. It is the same
    /// mechanism: the unit's timer on the systemd kind, the deadline file
    /// in the instance's Hub socket directory on the podman kind. Only
    /// [`DeadlineSet::Armed`] is proof that the host will stop it; an
    /// instance that is not going, one whose container was made without
    /// the means to read a deadline (an earlier release's), and a kind
    /// that has no moving deadline all answer [`DeadlineSet::NotGoing`].
    fn move_instance_deadline(
        &self,
        instance: &InstanceRef,
        deadline: Duration,
        grace: Duration,
    ) -> impl Future<Output = Result<DeadlineSet>> + Send {
        let _ = (instance, deadline, grace);
        async { Ok(DeadlineSet::NotGoing) }
    }

    /// Tells the backend, before it is asked to start the instance, the
    /// first deadline the instance is to carry (C75, piece 5.2d3): a kind
    /// that can make it part of the start does, so that an instance never
    /// runs for a moment without one. A kind that cannot ignores it, and
    /// the Hub arms the deadline after the start.
    fn deadline_before_start(&self, instance: &InstanceId, deadline: Duration, grace: Duration) {
        let _ = (instance, deadline, grace);
    }

    /// Whether an instance started now can be given a moving deadline, for
    /// a kind that has one (`Capabilities::moving_deadline`): a kind whose
    /// newly made workloads cannot hold one (the `kubernetes` kind with an
    /// agent image older than the Hub) says no, so that a space on one
    /// node is refused, while the deadlines it holds already are still
    /// moved on (piece 6.3-B).
    fn arms_new_instances(&self) -> bool {
        true
    }

    /// Whether the backend has volumes, asked anew each time: the
    /// `systemd` kind asks its helper. A kind that has none implements none
    /// of the five calls on volumes, and refuses a spec with volumes before
    /// it makes anything for it ([`crate::error::refuse_volumes`]).
    fn volume_support(&self) -> impl Future<Output = VolumeSupport> + Send {
        async { VolumeSupport::none(no_volumes_of(&self.capabilities().kind)) }
    }

    /// Makes the volume, empty. `hard`: with a quota that the file system
    /// enforces, or not at all (`volume.quota_unavailable`). `group` is the
    /// id the Hub chose, on `podman`; `None` on `systemd`, where the helper
    /// chooses it. A failure leaves nothing, but for one whose answer did
    /// not arrive: remove the volume then.
    fn create_volume(
        &self,
        id: VolumeId,
        quota: u64,
        hard: bool,
        group: Option<u32>,
    ) -> impl Future<Output = Result<MadeVolume>> + Send {
        let _ = (id, quota, hard, group);
        async { Err(no_volumes(&self.capabilities().kind)) }
    }

    /// Sets another quota. `hard` is what the volume was made with: there
    /// is nothing to set for a quota that is only measured, so the answer is
    /// then success, without a look at whether the volume is there.
    fn resize_volume(
        &self,
        id: VolumeId,
        quota: u64,
        hard: bool,
    ) -> impl Future<Output = Result<()>> + Send {
        let _ = (id, quota, hard);
        async { Err(no_volumes(&self.capabilities().kind)) }
    }

    /// Counts what the volume holds. It follows no link.
    fn measure_volume(&self, id: VolumeId) -> impl Future<Output = Result<VolumeUse>> + Send {
        let _ = id;
        async { Err(no_volumes(&self.capabilities().kind)) }
    }

    /// Removes the volume with everything in it, and says whether there was
    /// one. It follows no link. Answered busy
    /// ([`crate::error::Error::Busy`]) while something uses the volume; but
    /// the `process` kind does not look for that. The store does, before it
    /// lets a volume be removed, on every kind.
    fn remove_volume(&self, id: VolumeId) -> impl Future<Output = Result<bool>> + Send {
        let _ = id;
        async { Err(no_volumes(&self.capabilities().kind)) }
    }
}

/// Why a kind has no volumes, for [`VolumeSupport::reason`].
pub(crate) fn no_volumes_of(kind: &str) -> String {
    format!("a backend of the kind `{kind}` has no volumes in this release")
}

fn no_volumes(kind: &str) -> Error {
    Error::new(ErrorCode::VolumeUnsupported, no_volumes_of(kind))
}

/// A boxed future, as the object-safe interface returns.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// `Backend` in a form that works behind `Arc<dyn DynBackend>`. Every
/// `Backend` is one.
pub trait DynBackend: Send + Sync + 'static {
    fn capabilities(&self) -> Capabilities;
    fn prepare(&self, spec: EnvironmentSpec, log: LogSink)
    -> BoxFuture<'_, Result<EnvironmentRef>>;
    fn start(&self, spec: InstanceSpec) -> BoxFuture<'_, Result<InstanceRef>>;
    fn stop<'a>(&'a self, instance: &'a InstanceRef, grace: Duration) -> BoxFuture<'a, Result<()>>;
    fn list(&self) -> BoxFuture<'_, Result<Vec<ListedInstance>>>;
    fn status<'a>(&'a self, instance: &'a InstanceRef) -> BoxFuture<'a, Result<Status>>;
    fn probe<'a>(
        &'a self,
        instance: &'a InstanceRef,
        check: &'a Check,
    ) -> BoxFuture<'a, ProbeResult>;
    fn connect<'a>(&'a self, instance: &'a InstanceRef) -> BoxFuture<'a, Result<BoxStream>>;
    fn logs<'a>(
        &'a self,
        instance: &'a InstanceRef,
        from_offset: u64,
        follow: bool,
    ) -> BoxFuture<'a, Result<LogStream>>;
    fn prepare_space(&self, space: SpaceId) -> BoxFuture<'_, Result<PathBuf>>;
    fn remove_space(&self, space: SpaceId) -> BoxFuture<'_, Result<()>>;
    fn start_run(&self, spec: RunSpec) -> BoxFuture<'_, Result<RunRef>>;
    fn run_status<'a>(&'a self, run: &'a RunRef) -> BoxFuture<'a, Result<RunStatus>>;
    fn run_was_started<'a>(&'a self, run: &'a RunRef) -> BoxFuture<'a, Option<bool>>;
    fn start_record_lasts(&self) -> bool;
    fn runtime_refusal(&self) -> Option<String>;
    fn retry_runtime(&self) -> BoxFuture<'_, Result<()>>;
    fn runtime_test(&self) -> bool;
    fn stop_run<'a>(&'a self, run: &'a RunRef, grace: Duration) -> BoxFuture<'a, Result<()>>;
    fn finish_run<'a>(
        &'a self,
        run: &'a RunRef,
        keep_output: bool,
    ) -> BoxFuture<'a, Result<RunFinished>>;
    fn remove_run<'a>(&'a self, run: &'a RunRef) -> BoxFuture<'a, Result<()>>;
    fn hub_socket_dir<'a>(
        &'a self,
        space: SpaceId,
        instance: &'a InstanceId,
    ) -> BoxFuture<'a, Result<HubSocketPlace>>;
    fn remove_hub_socket_dir<'a>(&'a self, instance: &'a InstanceId) -> BoxFuture<'a, Result<()>>;
    fn hub_socket_dirs(&self) -> BoxFuture<'_, Result<Vec<InstanceId>>>;

    // No operation has a default: an implementation that wraps another,
    // as the Hub's, states every one (C124(1)).

    fn space_data_empty(&self, space: SpaceId) -> BoxFuture<'_, Result<bool>>;
    fn hand_over_space(&self, space: SpaceId) -> BoxFuture<'_, Result<()>>;
    fn take_space(&self, space: SpaceId) -> BoxFuture<'_, Result<PathBuf>>;
    fn space_data_size(&self, space: SpaceId) -> BoxFuture<'_, Result<Option<u64>>>;
    fn room_for_move(&self, bytes: u64) -> BoxFuture<'_, Result<()>>;
    fn move_refusal(&self, asked: &str, space: SpaceId, error: Error) -> Error;
    fn establish(&self) -> BoxFuture<'_, Result<Capabilities>>;
    fn housekeeping(&self) -> BoxFuture<'_, Result<()>>;
    fn kind_version(&self) -> String;
    fn establish_needed(&self, last: Option<LastEstablished>) -> BoxFuture<'_, bool>;
    fn attempts(&self) -> Option<Vec<ProbeCheck>>;
    fn images(&self) -> BoxFuture<'_, Result<Vec<FoundImage>>>;
    fn images_listed(&self) -> BoxFuture<'_, Result<Vec<FoundImage>>>;
    fn unreadable_notes(&self) -> BoxFuture<'_, Vec<String>>;
    fn check_report(&self) -> BoxFuture<'_, KindReport>;
    fn move_run_deadline<'a>(
        &'a self,
        run: &'a RunRef,
        deadline: Duration,
        grace: Duration,
    ) -> BoxFuture<'a, Result<DeadlineSet>>;
    fn move_instance_deadline<'a>(
        &'a self,
        instance: &'a InstanceRef,
        deadline: Duration,
        grace: Duration,
    ) -> BoxFuture<'a, Result<DeadlineSet>>;
    fn deadline_before_start(&self, instance: &InstanceId, deadline: Duration, grace: Duration);
    fn arms_new_instances(&self) -> bool;
    fn volume_support(&self) -> BoxFuture<'_, VolumeSupport>;
    fn create_volume(
        &self,
        id: VolumeId,
        quota: u64,
        hard: bool,
        group: Option<u32>,
    ) -> BoxFuture<'_, Result<MadeVolume>>;
    fn resize_volume(&self, id: VolumeId, quota: u64, hard: bool) -> BoxFuture<'_, Result<()>>;
    fn measure_volume(&self, id: VolumeId) -> BoxFuture<'_, Result<VolumeUse>>;
    fn remove_volume(&self, id: VolumeId) -> BoxFuture<'_, Result<bool>>;
}

impl<T: Backend> DynBackend for T {
    fn capabilities(&self) -> Capabilities {
        Backend::capabilities(self)
    }
    fn prepare(
        &self,
        spec: EnvironmentSpec,
        log: LogSink,
    ) -> BoxFuture<'_, Result<EnvironmentRef>> {
        Box::pin(Backend::prepare(self, spec, log))
    }
    fn start(&self, spec: InstanceSpec) -> BoxFuture<'_, Result<InstanceRef>> {
        Box::pin(Backend::start(self, spec))
    }
    fn stop<'a>(&'a self, instance: &'a InstanceRef, grace: Duration) -> BoxFuture<'a, Result<()>> {
        Box::pin(Backend::stop(self, instance, grace))
    }
    fn list(&self) -> BoxFuture<'_, Result<Vec<ListedInstance>>> {
        Box::pin(Backend::list(self))
    }
    fn status<'a>(&'a self, instance: &'a InstanceRef) -> BoxFuture<'a, Result<Status>> {
        Box::pin(Backend::status(self, instance))
    }
    fn probe<'a>(
        &'a self,
        instance: &'a InstanceRef,
        check: &'a Check,
    ) -> BoxFuture<'a, ProbeResult> {
        Box::pin(Backend::probe(self, instance, check))
    }
    fn connect<'a>(&'a self, instance: &'a InstanceRef) -> BoxFuture<'a, Result<BoxStream>> {
        Box::pin(Backend::connect(self, instance))
    }
    fn logs<'a>(
        &'a self,
        instance: &'a InstanceRef,
        from_offset: u64,
        follow: bool,
    ) -> BoxFuture<'a, Result<LogStream>> {
        Box::pin(Backend::logs(self, instance, from_offset, follow))
    }
    fn prepare_space(&self, space: SpaceId) -> BoxFuture<'_, Result<PathBuf>> {
        Box::pin(Backend::prepare_space(self, space))
    }
    fn remove_space(&self, space: SpaceId) -> BoxFuture<'_, Result<()>> {
        Box::pin(Backend::remove_space(self, space))
    }
    fn start_run(&self, spec: RunSpec) -> BoxFuture<'_, Result<RunRef>> {
        Box::pin(Backend::start_run(self, spec))
    }
    fn run_status<'a>(&'a self, run: &'a RunRef) -> BoxFuture<'a, Result<RunStatus>> {
        Box::pin(Backend::run_status(self, run))
    }
    fn run_was_started<'a>(&'a self, run: &'a RunRef) -> BoxFuture<'a, Option<bool>> {
        Box::pin(Backend::run_was_started(self, run))
    }
    fn start_record_lasts(&self) -> bool {
        Backend::start_record_lasts(self)
    }
    fn runtime_refusal(&self) -> Option<String> {
        Backend::runtime_refusal(self)
    }
    fn retry_runtime(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(Backend::retry_runtime(self))
    }
    fn runtime_test(&self) -> bool {
        Backend::runtime_test(self)
    }
    fn stop_run<'a>(&'a self, run: &'a RunRef, grace: Duration) -> BoxFuture<'a, Result<()>> {
        Box::pin(Backend::stop_run(self, run, grace))
    }
    fn finish_run<'a>(
        &'a self,
        run: &'a RunRef,
        keep_output: bool,
    ) -> BoxFuture<'a, Result<RunFinished>> {
        Box::pin(Backend::finish_run(self, run, keep_output))
    }
    fn remove_run<'a>(&'a self, run: &'a RunRef) -> BoxFuture<'a, Result<()>> {
        Box::pin(Backend::remove_run(self, run))
    }
    fn hub_socket_dir<'a>(
        &'a self,
        space: SpaceId,
        instance: &'a InstanceId,
    ) -> BoxFuture<'a, Result<HubSocketPlace>> {
        Box::pin(Backend::hub_socket_dir(self, space, instance))
    }
    fn remove_hub_socket_dir<'a>(&'a self, instance: &'a InstanceId) -> BoxFuture<'a, Result<()>> {
        Box::pin(Backend::remove_hub_socket_dir(self, instance))
    }
    fn hub_socket_dirs(&self) -> BoxFuture<'_, Result<Vec<InstanceId>>> {
        Box::pin(Backend::hub_socket_dirs(self))
    }
    fn space_data_empty(&self, space: SpaceId) -> BoxFuture<'_, Result<bool>> {
        Box::pin(Backend::space_data_empty(self, space))
    }
    fn hand_over_space(&self, space: SpaceId) -> BoxFuture<'_, Result<()>> {
        Box::pin(Backend::hand_over_space(self, space))
    }
    fn take_space(&self, space: SpaceId) -> BoxFuture<'_, Result<PathBuf>> {
        Box::pin(Backend::take_space(self, space))
    }
    fn space_data_size(&self, space: SpaceId) -> BoxFuture<'_, Result<Option<u64>>> {
        Box::pin(Backend::space_data_size(self, space))
    }
    fn room_for_move(&self, bytes: u64) -> BoxFuture<'_, Result<()>> {
        Box::pin(Backend::room_for_move(self, bytes))
    }
    fn move_refusal(&self, asked: &str, space: SpaceId, error: Error) -> Error {
        Backend::move_refusal(self, asked, space, error)
    }
    fn establish(&self) -> BoxFuture<'_, Result<Capabilities>> {
        Box::pin(Backend::establish(self))
    }
    fn housekeeping(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(Backend::housekeeping(self))
    }
    fn kind_version(&self) -> String {
        Backend::kind_version(self)
    }
    fn establish_needed(&self, last: Option<LastEstablished>) -> BoxFuture<'_, bool> {
        Box::pin(Backend::establish_needed(self, last))
    }
    fn attempts(&self) -> Option<Vec<ProbeCheck>> {
        Backend::attempts(self)
    }
    fn images(&self) -> BoxFuture<'_, Result<Vec<FoundImage>>> {
        Box::pin(Backend::images(self))
    }
    fn images_listed(&self) -> BoxFuture<'_, Result<Vec<FoundImage>>> {
        Box::pin(Backend::images_listed(self))
    }
    fn unreadable_notes(&self) -> BoxFuture<'_, Vec<String>> {
        Box::pin(Backend::unreadable_notes(self))
    }
    fn check_report(&self) -> BoxFuture<'_, KindReport> {
        Box::pin(Backend::check_report(self))
    }
    fn move_run_deadline<'a>(
        &'a self,
        run: &'a RunRef,
        deadline: Duration,
        grace: Duration,
    ) -> BoxFuture<'a, Result<DeadlineSet>> {
        Box::pin(Backend::move_run_deadline(self, run, deadline, grace))
    }
    fn move_instance_deadline<'a>(
        &'a self,
        instance: &'a InstanceRef,
        deadline: Duration,
        grace: Duration,
    ) -> BoxFuture<'a, Result<DeadlineSet>> {
        Box::pin(Backend::move_instance_deadline(
            self, instance, deadline, grace,
        ))
    }
    fn deadline_before_start(&self, instance: &InstanceId, deadline: Duration, grace: Duration) {
        Backend::deadline_before_start(self, instance, deadline, grace)
    }
    fn arms_new_instances(&self) -> bool {
        Backend::arms_new_instances(self)
    }
    fn volume_support(&self) -> BoxFuture<'_, VolumeSupport> {
        Box::pin(Backend::volume_support(self))
    }
    fn create_volume(
        &self,
        id: VolumeId,
        quota: u64,
        hard: bool,
        group: Option<u32>,
    ) -> BoxFuture<'_, Result<MadeVolume>> {
        Box::pin(Backend::create_volume(self, id, quota, hard, group))
    }
    fn resize_volume(&self, id: VolumeId, quota: u64, hard: bool) -> BoxFuture<'_, Result<()>> {
        Box::pin(Backend::resize_volume(self, id, quota, hard))
    }
    fn measure_volume(&self, id: VolumeId) -> BoxFuture<'_, Result<VolumeUse>> {
        Box::pin(Backend::measure_volume(self, id))
    }
    fn remove_volume(&self, id: VolumeId) -> BoxFuture<'_, Result<bool>> {
        Box::pin(Backend::remove_volume(self, id))
    }
}

/// Planning and removing environments. `DynBackend::prepare` builds one;
/// what comes before a build and after an environment's last use is not
/// part of that interface, so the Hub passes it in beside the backend.
/// Implemented for the environment builder and for the backends that own
/// one.
pub trait Environments: Send + Sync + 'static {
    /// Reads the lockfile a plan names, chooses the interpreter and
    /// computes the environment's key. Nothing is built.
    fn plan(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
    ) -> Result<EnvironmentSpec>;

    /// As `plan`, for a plan with extra build steps: the environment is
    /// then private to the space and to the bundle `bundle`, and its key
    /// covers the steps. Without steps it is `plan`
    /// ([`plan_then_steps`]).
    fn plan_with_steps(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[openseat_types::plan::PlanStep],
        bundle: &str,
    ) -> Result<EnvironmentSpec>;

    /// Whether a Rust build on this backend may use what earlier ones
    /// downloaded and compiled: then [`Environments::plan_with_cache`] plans it
    /// (RS-22). A wrapper must forward both.
    fn caches_rust(&self) -> bool {
        false
    }

    /// As `plan`, for a Rust build that may use `cache`, which is part of its
    /// key. On a backend that caches nothing it is `plan`.
    fn plan_with_cache(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        cache: crate::env::BuildCache,
    ) -> Result<EnvironmentSpec> {
        let _ = cache;
        self.plan(plan, bundle_dir, space)
    }

    /// As `plan_with_steps`, inside an image (stage 4.3): the interpreter
    /// is chosen among the image's, and the image's id is part of the key
    /// (`platform.image`). A kind without images refuses it
    /// ([`no_images`]).
    fn plan_on_image(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[openseat_types::plan::PlanStep],
        bundle: &str,
        image: &ImageUse,
    ) -> Result<EnvironmentSpec>;

    /// What the kind refuses of a plan on an image, asked when the
    /// deployment is planned, before anything is planned on the image, so
    /// that the refusal has the plan's phase and the cause's code
    /// (C138(10)). Nothing, for a kind that builds whatever it plans. Stated
    /// by every kind, so that a wrapper cannot forget to forward it.
    fn refused_on_image(
        &self,
        plan: &EnvironmentPlan,
        steps: &[openseat_types::plan::PlanStep],
    ) -> Result<()>;

    /// Whether the backend, as it is installed now, can build the environment
    /// of `plan` at all. Asked when the deployment is planned, before anything
    /// is copied or fetched, so that the refusal has the plan's phase. `Ok`
    /// for a kind that needs nothing for it but what `plan` checks. Stated by
    /// every kind, so that a wrapper cannot forget to forward it.
    fn able_to_build(&self, plan: &EnvironmentPlan) -> BoxFuture<'_, Result<()>>;

    /// Checks an uploaded program: the file `path` of the unpacked bundle, at
    /// most `max` bytes, against the sandbox its instances get (RS-26). The
    /// file is read and never run. A `binary.*` refusal says what to change.
    ///
    /// Refused where a kind does not state it: such a kind runs none. A
    /// wrapper must forward it.
    fn check_binary(
        &self,
        bundle_dir: &Path,
        path: &str,
        max: u64,
    ) -> Result<openseat_types::plan::CheckedBinary> {
        let _ = (bundle_dir, path, max);
        Err(crate::env::uploaded_program_refused())
    }

    /// Whether the finished environment was built for another platform
    /// than this host's. `None` when there is no finished environment.
    fn platform_changed(&self, key: &str) -> Option<bool>;

    /// Removes an environment's files. Succeeds when there are none.
    /// Under the lock a build of the key holds: `still_unused`, when
    /// given, is asked first and its error ends the call with nothing
    /// removed (C129(2)); then what a cut-off build left is put right
    /// ([`Environments::heal`]), and nothing that is partly removed is
    /// ever believed finished or put back.
    fn remove(&self, key: &str, still_unused: Option<ReplaceCheck>) -> BoxFuture<'_, Result<()>>;

    /// Puts right what a build of `key` that was cut off left: the
    /// runner discards what is still the build's, and an earlier
    /// environment set aside is put back. Succeeds when there is nothing.
    fn heal(&self, key: &str) -> BoxFuture<'_, Result<()>>;

    /// [`Environments::heal`] for each key under a bare name (no claim
    /// number) that an earlier release left, once, at the Hub's start. A
    /// name with a claim number may be another member's build and is never
    /// touched. The keys that could not be put right, each with its error.
    /// A backend that keeps no such trees has nothing to do.
    fn heal_bare(&self) -> BoxFuture<'_, Vec<(String, Error)>> {
        Box::pin(async { Vec::new() })
    }

    /// Chooses package versions for a Python package file in the sandbox
    /// of a build (stage 3b): the resolution of a converted bundle that
    /// came without a lockfile. One that cannot refuses
    /// ([`cannot_resolve`]).
    fn resolve(&self, request: ResolveRequest, log: LogSink) -> BoxFuture<'_, Result<Resolved>>;

    /// Removes what a resolution of this id left when the Hub stopped
    /// during it. Succeeds when there is nothing.
    fn discard_resolution(&self, id: BuildId) -> BoxFuture<'_, Result<()>>;

    /// Whether the environment at `path` is surely not there, asked before
    /// each start that needs it. A place that cannot be looked at (a shared
    /// directory that does not answer) is an error, never "missing". A kind
    /// that keeps its trees where the Hub cannot look answers `false`, and
    /// finds the cause itself when a start fails.
    fn environment_missing(&self, path: &Path) -> BoxFuture<'_, std::io::Result<bool>>;
}

/// `environment_missing` of a kind whose trees the Hub reads in its data
/// directory: one look at the disk.
pub fn no_tree_at(path: &Path) -> BoxFuture<'static, std::io::Result<bool>> {
    let path = path.to_owned();
    Box::pin(async move { Ok(!openseat_types::shared::files::is_dir(&path).await?) })
}

// Every method of `Environments` and `DynBackend` is stated by each
// implementation: a wrapper that forgets one does not compile (C124(1)).
// What most of them answer:

/// `plan_with_steps` as the environment builder makes it: `plan`, then the
/// steps ([`crate::env::with_steps`]).
pub fn plan_then_steps(
    environments: &(impl Environments + ?Sized),
    plan: &EnvironmentPlan,
    bundle_dir: &Path,
    space: SpaceId,
    steps: &[openseat_types::plan::PlanStep],
    bundle: &str,
) -> Result<EnvironmentSpec> {
    crate::env::refuse_steps_for_programs(plan, steps)?;
    let spec = environments.plan(plan, bundle_dir, space)?;
    Ok(crate::env::with_steps(spec, steps, bundle_dir, bundle))
}

/// What a backend without images answers to `plan_on_image`.
pub fn no_images() -> Error {
    crate::error::unsupported_here(
        "this backend has no images: only the `podman` kind plans an environment inside one",
    )
}

/// What a backend that cannot choose package versions answers to
/// `resolve`.
pub fn cannot_resolve() -> Error {
    Error::new(
        ErrorCode::ConnectResolveFailed,
        "this server cannot choose package versions",
    )
}

impl Environments for EnvBuilder {
    fn refused_on_image(
        &self,
        _: &EnvironmentPlan,
        _: &[openseat_types::plan::PlanStep],
    ) -> Result<()> {
        Ok(())
    }

    fn able_to_build(&self, _: &EnvironmentPlan) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// The `process` backend's way: a child process of the Hub. Tests
    /// that give the deployer a bare builder get this.
    fn resolve(&self, request: ResolveRequest, log: LogSink) -> BoxFuture<'_, Result<Resolved>> {
        Box::pin(
            async move { EnvBuilder::resolve(self, &request, log, &crate::env::LocalRunner).await },
        )
    }

    fn discard_resolution(&self, id: BuildId) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move { EnvBuilder::discard_resolution(self, id) })
    }

    fn plan(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
    ) -> Result<EnvironmentSpec> {
        EnvBuilder::plan(self, plan, bundle_dir, space)
    }

    fn plan_with_steps(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[openseat_types::plan::PlanStep],
        bundle: &str,
    ) -> Result<EnvironmentSpec> {
        plan_then_steps(self, plan, bundle_dir, space, steps, bundle)
    }

    fn plan_on_image(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[openseat_types::plan::PlanStep],
        bundle: &str,
        image: &ImageUse,
    ) -> Result<EnvironmentSpec> {
        let _ = (plan, bundle_dir, space, steps, bundle, image);
        Err(no_images())
    }

    fn check_binary(
        &self,
        bundle_dir: &Path,
        path: &str,
        max: u64,
    ) -> Result<openseat_types::plan::CheckedBinary> {
        EnvBuilder::check_binary(self, bundle_dir, path, max)
    }

    fn platform_changed(&self, key: &str) -> Option<bool> {
        EnvBuilder::platform_changed(self, key)
    }

    fn remove(&self, key: &str, still_unused: Option<ReplaceCheck>) -> BoxFuture<'_, Result<()>> {
        let key = key.to_owned();
        Box::pin(async move {
            EnvBuilder::remove(self, &key, still_unused, &crate::env::LocalRunner).await
        })
    }

    fn heal(&self, key: &str) -> BoxFuture<'_, Result<()>> {
        let key = key.to_owned();
        Box::pin(async move { EnvBuilder::heal(self, &key, &crate::env::LocalRunner).await })
    }

    fn heal_bare(&self) -> BoxFuture<'_, Vec<(String, Error)>> {
        Box::pin(EnvBuilder::heal_bare(self, &crate::env::LocalRunner))
    }

    fn environment_missing(&self, path: &Path) -> BoxFuture<'_, std::io::Result<bool>> {
        no_tree_at(path)
    }
}

/// `Environments` for a backend that owns an environment builder and
/// resolves in its own way. Each kind invokes it in its own module, with its
/// `able_to_build` in the braces.
macro_rules! environments_of_backend {
    ($backend:ty, { $($own:tt)* }) => {
        impl $crate::backend::Environments for $backend {
            $($own)*

            // Neither kind has images.
            fn refused_on_image(
                &self,
                _: &openseat_types::plan::EnvironmentPlan,
                _: &[openseat_types::plan::PlanStep],
            ) -> openseat_types::error::Result<()> {
                Ok(())
            }

            fn plan(
                &self,
                plan: &openseat_types::plan::EnvironmentPlan,
                bundle_dir: &std::path::Path,
                space: openseat_types::id::SpaceId,
            ) -> openseat_types::error::Result<$crate::backend::EnvironmentSpec> {
                self.env_builder().plan(plan, bundle_dir, space)
            }

            fn plan_with_steps(
                &self,
                plan: &openseat_types::plan::EnvironmentPlan,
                bundle_dir: &std::path::Path,
                space: openseat_types::id::SpaceId,
                steps: &[openseat_types::plan::PlanStep],
                bundle: &str,
            ) -> openseat_types::error::Result<$crate::backend::EnvironmentSpec> {
                $crate::backend::plan_then_steps(self, plan, bundle_dir, space, steps, bundle)
            }

            fn plan_on_image(
                &self,
                plan: &openseat_types::plan::EnvironmentPlan,
                bundle_dir: &std::path::Path,
                space: openseat_types::id::SpaceId,
                steps: &[openseat_types::plan::PlanStep],
                bundle: &str,
                image: &$crate::backend::ImageUse,
            ) -> openseat_types::error::Result<$crate::backend::EnvironmentSpec> {
                let _ = (plan, bundle_dir, space, steps, bundle, image);
                Err($crate::backend::no_images())
            }

            fn check_binary(
                &self,
                bundle_dir: &std::path::Path,
                path: &str,
                max: u64,
            ) -> openseat_types::error::Result<openseat_types::plan::CheckedBinary> {
                self.env_builder().check_binary(bundle_dir, path, max)
            }

            fn platform_changed(&self, key: &str) -> Option<bool> {
                self.env_builder().platform_changed(key)
            }

            fn remove(
                &self,
                key: &str,
                still_unused: Option<$crate::backend::ReplaceCheck>,
            ) -> $crate::backend::BoxFuture<'_, openseat_types::error::Result<()>> {
                let key = key.to_owned();
                Box::pin(async move {
                    <$backend>::remove_environment(self, &key, still_unused).await
                })
            }

            fn heal(
                &self,
                key: &str,
            ) -> $crate::backend::BoxFuture<'_, openseat_types::error::Result<()>> {
                let key = key.to_owned();
                Box::pin(async move { <$backend>::heal_environment(self, &key).await })
            }

            fn heal_bare(
                &self,
            ) -> $crate::backend::BoxFuture<'_, Vec<(String, openseat_types::error::Error)>> {
                Box::pin(<$backend>::heal_bare_environments(self))
            }

            fn environment_missing(
                &self,
                path: &std::path::Path,
            ) -> $crate::backend::BoxFuture<'_, std::io::Result<bool>> {
                $crate::backend::no_tree_at(path)
            }

            fn resolve(
                &self,
                request: $crate::env::ResolveRequest,
                log: $crate::backend::LogSink,
            ) -> $crate::backend::BoxFuture<'_, openseat_types::error::Result<$crate::env::Resolved>>
            {
                Box::pin(async move { <$backend>::resolve(self, &request, log).await })
            }

            fn discard_resolution(
                &self,
                id: openseat_types::id::BuildId,
            ) -> $crate::backend::BoxFuture<'_, openseat_types::error::Result<()>> {
                Box::pin(async move { <$backend>::discard_resolution(self, id).await })
            }
        }
    };
}
pub(crate) use environments_of_backend;

/// An error for something the Hub's own host got wrong, such as a file that
/// cannot be written. A full disk is reported as `storage.no_space`.
pub(crate) fn io_error(what: &str, err: &std::io::Error) -> Error {
    let code = if err.kind() == std::io::ErrorKind::StorageFull {
        ErrorCode::StorageNoSpace
    } else {
        ErrorCode::InstanceLost
    };
    Error::new(code, format!("{what}: {err}"))
}

/// The error for an instance the backend does not hold.
pub(crate) fn unknown_instance(instance: &InstanceRef) -> Error {
    Error::new(
        ErrorCode::InstanceLost,
        format!("the backend holds no instance `{instance}`; it has ended or was never started"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_required_protection_is_named() {
        let mut caps = Capabilities::uniform("test", &Established::Tested);
        caps.protections[2].instances = Established::missing("no cgroup");
        caps.protections[4].instances = Established::Partial {
            limit: "deny only".into(),
        };
        assert!(caps.require(&[Protection::FsIsolation]).is_ok());
        let err = caps.require(&Protection::ALL).unwrap_err();
        assert_eq!(err.code, ErrorCode::IsolationProtectionMissing);
        assert!(err.message.contains("resource_limits"));
        // A partial protection does not meet a requirement.
        assert!(err.message.contains("network_policy"));
        assert!(!err.message.contains("fs_isolation"));
        assert_eq!(
            caps.missing(&Protection::ALL),
            vec![Protection::ResourceLimits, Protection::NetworkPolicy]
        );
    }

    #[test]
    fn pending_is_neither_present_nor_missing_and_reads_back() {
        let pending = Established::pending("not probed yet");
        assert!(!pending.is_present());
        assert!(!pending.is_missing_or_partial());
        let json = serde_json::to_value(&pending).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"state": "pending", "reason": "not probed yet"})
        );
        assert_eq!(
            serde_json::from_value::<Established>(json).unwrap(),
            pending
        );
        let caps = Capabilities::uniform("k", &pending);
        assert_eq!(caps.missing(&Protection::ALL).len(), 6);
        assert!(caps.require(&[Protection::FsIsolation]).is_err());
    }

    #[test]
    fn a_record_without_the_new_declarations_reads_with_those_of_this_host() {
        let mut stored =
            serde_json::to_value(Capabilities::uniform("old", &Established::Tested)).unwrap();
        for key in [
            "location",
            "storage",
            "output",
            "file_work",
            "capacity",
            "platforms",
        ] {
            stored.as_object_mut().unwrap().remove(key).unwrap();
        }
        let read: Capabilities = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(read, Capabilities::uniform("old", &Established::Tested));
        // Whether it is for testing is never assumed.
        stored
            .as_object_mut()
            .unwrap()
            .remove("testing_only")
            .unwrap();
        assert!(serde_json::from_value::<Capabilities>(stored).is_err());
        assert_eq!(
            serde_json::to_value(ListenMode::Tcp).unwrap(),
            serde_json::json!("tcp")
        );
        assert_eq!(
            serde_json::to_value(FileWork::Workload).unwrap(),
            serde_json::json!("workload")
        );
    }

    /// C139(2), (5): a record from before runs had a column of their own
    /// is read as far as it goes: its runs' column is pending, and a run
    /// is refused by it while instances are not.
    #[test]
    fn a_record_without_the_runs_column_reads_it_as_pending() {
        let mut stored =
            serde_json::to_value(Capabilities::uniform("old", &Established::Tested)).unwrap();
        for report in stored["protections"].as_array_mut().unwrap() {
            report.as_object_mut().unwrap().remove("runs").unwrap();
        }
        let read: Capabilities = serde_json::from_value(stored).unwrap();
        for report in &read.protections {
            assert_eq!(report.instances, Established::Tested);
            assert_eq!(report.runs, Established::runs_not_recorded());
        }
        assert!(
            read.missing_for(&Protection::ALL, Work::Instances)
                .is_empty()
        );
        assert_eq!(read.missing_for(&Protection::ALL, Work::Runs).len(), 6);
        assert!(read.missing_for(&Protection::ALL, Work::Builds).is_empty());
    }

    #[test]
    fn unprotected_follows_what_was_established_protection_by_protection() {
        let set = |protection: Protection, instances: Established, builds: Established| {
            let mut caps = Capabilities::uniform("k", &Established::Tested);
            let report = caps
                .protections
                .iter_mut()
                .find(|r| r.protection == protection)
                .unwrap();
            report.instances = instances;
            report.builds = builds;
            caps
        };
        let partial = || Established::Partial {
            limit: "some".into(),
        };
        let missing = || Established::missing("seen");
        let pending = || Established::pending("not yet");
        let tested = || Established::Tested;
        assert!(!Capabilities::uniform("k", &Established::Tested).unprotected());
        assert!(!Capabilities::uniform("k", &pending()).unprotected());
        // distinct_identity: missing or partial, instances or builds.
        assert!(set(Protection::DistinctIdentity, missing(), tested()).unprotected());
        assert!(set(Protection::DistinctIdentity, tested(), partial()).unprotected());
        assert!(!set(Protection::DistinctIdentity, pending(), pending()).unprotected());
        // fs_isolation: missing only.
        assert!(set(Protection::FsIsolation, tested(), missing()).unprotected());
        assert!(!set(Protection::FsIsolation, partial(), partial()).unprotected());
        assert!(!set(Protection::FsIsolation, pending(), tested()).unprotected());
        // The others never.
        for protection in [
            Protection::ResourceLimits,
            Protection::PeerIsolation,
            Protection::NetworkPolicy,
            Protection::SurvivesHubRestart,
        ] {
            assert!(!set(protection, missing(), missing()).unprotected());
        }

        // An instance is refused by a required protection established
        // missing or partial for instances, never by a pending one.
        let required = [Protection::FsIsolation, Protection::ResourceLimits];
        let caps = set(Protection::FsIsolation, pending(), missing());
        assert_eq!(caps.refuses_instance(&required), None);
        let caps = set(Protection::FsIsolation, partial(), tested());
        assert_eq!(
            caps.refuses_instance(&required),
            Some(vec![Protection::FsIsolation])
        );
        let caps = set(Protection::ResourceLimits, missing(), tested());
        assert_eq!(
            caps.refuses_instance(&required),
            Some(vec![Protection::ResourceLimits])
        );
        assert_eq!(caps.refuses_instance(&[]), None);

        // A protection the declaration leaves out reads as missing.
        for left_out in [Protection::DistinctIdentity, Protection::FsIsolation] {
            let mut caps = Capabilities::uniform("k", &Established::Tested);
            caps.protections.retain(|r| r.protection != left_out);
            assert!(caps.unprotected(), "{left_out:?}");
            assert_eq!(caps.refuses_instance(&[left_out]), Some(vec![left_out]));
            assert!(!caps.has(left_out));
        }
        let mut caps = Capabilities::uniform("k", &Established::Tested);
        caps.protections
            .retain(|r| r.protection != Protection::NetworkPolicy);
        assert!(!caps.unprotected());
        assert_eq!(
            caps.refuses_instance(&[Protection::NetworkPolicy]),
            Some(vec![Protection::NetworkPolicy])
        );
    }

    #[test]
    fn nothing_required_is_always_met() {
        let caps = Capabilities::uniform("test", &Established::missing("none"));
        assert!(caps.require(&[]).is_ok());
        assert!(!caps.has(Protection::PeerIsolation));
        assert!(!caps.has_for_builds(Protection::NetworkPolicy));
    }

    #[test]
    fn a_check_takes_its_values_from_the_plan() {
        let readiness = Readiness::HttpGet {
            path: "/healthz".into(),
            expect_status: vec![200, 204],
            interval: openseat_types::units::Duration::from_secs(1),
            timeout: Some(openseat_types::units::Duration::from_millis(250)),
        };
        let check = Check::from_readiness(&readiness);
        assert_eq!(check.path, "/healthz");
        assert_eq!(check.expect_status, vec![200, 204]);
        assert_eq!(check.timeout, Duration::from_millis(250));
    }

    #[test]
    fn a_full_disk_has_its_own_code() {
        let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
        assert_eq!(io_error("x", &full).code, ErrorCode::StorageNoSpace);
        let other = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(io_error("x", &other).code, ErrorCode::InstanceLost);
    }
}
