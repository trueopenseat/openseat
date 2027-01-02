//! The `podman` kind (piece 4.3-F): instances in rootless containers of
//! the runtime user, reached through Podman's API.
//!
//! *   **Establishment** ([`Backend::establish`]): the checks of the
//!     host and of the runtime ([`check::run`], C71, C100, C106), the
//!     ids the records hold (C125(2)), the image maintenance runs in, the
//!     service's limits (one probe container; made and inspected but
//!     never started when the record is taken), the protections
//!     (the probes of [`establish`], unless `establish_needed` took the
//!     record, C83), the maintenance's start ([`trees::start`]) and the
//!     log watcher (C96). A refusal is `backend.runtime_refused` and a
//!     socket that does not answer `backend.runtime_unavailable`; either
//!     leaves every protection `Pending` and starts nothing.
//! *   **Instances**: one container each, named `openseat-<instance id>`,
//!     labelled with the Hub's label and the instance's metadata (so that
//!     `list` reads them back from Podman, which content cannot change).
//!     Its bundle is archived into an operation directory and unpacked by
//!     maintenance into `data/bundles/<space>/<instance id>`, its own copy,
//!     removed at the stop. Its runtime directory, environment file and
//!     Hub socket carry C91's entries ([`rundir`]).
//! *   **Paths.** The deployer names the Hub's own paths (its runtime
//!     directory, the space's data, the bundle, the environment). A
//!     container sees the kind's trees at fixed paths ([`DATA_ROOT`],
//!     [`RUN_ROOT`]), so those prefixes are put in place of the Hub's in
//!     the command, the environment and the working directory.
//! *   **Status** by C97 ([`lifetime`]): only positive evidence of loss.
//! *   **Spaces**: made and removed by maintenance; a space's removal finds
//!     what is its by ownership (C132(3)).
//!
//! *   **Images** ([`super::images`], piece 4.3-G, C138): each configured
//!     reference resolved to an id, each id examined once per verdict by a
//!     self-test container, its record kept by the Hub.
//! *   **Environments** ([`build`], piece 4.3-G): built in place in
//!     `data/envs/<key>` by build containers, inside the image the key
//!     names.
//!
//! *   **Runs** ([`runs`], piece 4.3-H, C90, C136): one container each,
//!     shaped as an instance, with the run's working copy and output in
//!     `data/runs/<run>`, its log through a socket the Hub listens on, and
//!     its end decided from Podman's state and the Hub's notes.
//!
//! *   **Volumes** ([`volumes`], GX4): made, measured and removed by
//!     maintenance, and mounted into instances and runs.

#[path = "build.rs"]
pub mod build;
#[path = "moving.rs"]
pub mod moving;
#[path = "runs.rs"]
pub mod runs;
#[path = "volumes.rs"]
pub mod volumes;

use crate::backend::{
    Backend, BoxStream, Capabilities, Check, EnvironmentRef, EnvironmentSpec, Established,
    ExitReason, FileWork, FoundImage, HubSocketPlace, InstanceRef, LastEstablished, ListedInstance,
    ListenMode, Location, LogSink, MadeVolume, Output, ProbeResult, ProtectionReport, RunRef,
    Status, Storage, VolumeSupport, VolumeUse, io_error, unknown_instance,
};
use crate::connect::{self, Owner};
use crate::logs::{self, LogStream};
use crate::podman::api::{self, ApiError, Client, ContainerInspect, Info};
use crate::podman::check::{self, Host, Refusal};
use crate::podman::drift::{self, ServiceLimits};
use crate::podman::establish::{self, Probing, Undecided};
use crate::podman::lifetime::{self, Conmon};
use crate::podman::maint::{
    self, Maint, MaintError, MaintImage, MaintLimits, MaintOp, RUNTIME_ID, Runtime, Tree,
};
use crate::podman::spec::{
    self, ContainerPlan, DATA_ROOT, HUB_LABEL, ImageEnv, Mount, Net, ROLE_LABEL, RUN_ROOT, Role,
};
use crate::podman::transfer::{Transfer, TransferError};
use crate::podman::{ids, images, netrules, rundir, trees};
use crate::set::Records;
use openseat_types::config::{ImageConfig, PodmanConfig};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::helper_protocol::ProbeCheck;
use openseat_types::id::{InstanceId, SpaceId, VolumeId};
use openseat_types::paths::{HUB_SOCKET_NAME, Layout, SOCKET_NAME};
use openseat_types::podman::{check_stored_uids, socket_dir};
use openseat_types::settings::Network;
use openseat_types::spec::{InstanceMetadata, InstanceSpec, RunFinished, RunSpec, RunStatus};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The keep tag of one image id (C148(3)).
#[derive(Default)]
struct ImageKeep {
    /// Held for reading by each start from its decision until what it
    /// starts exists, and for writing by the pass while it removes the
    /// tag.
    held: Arc<tokio::sync::RwLock<()>>,
    /// At most one tag call for the image at a time (C147(2)).
    tagging: tokio::sync::Mutex<()>,
    /// When a start last chose the image, in the order of `keep_order`.
    chosen: std::sync::atomic::AtomicU64,
}

impl ImageKeep {
    /// A start chose the image, at `number` in the order of
    /// `keep_order`. The order only grows: a start that drew an earlier
    /// number, and comes here after a later one, does not put it back
    /// (C149(5)).
    fn choose(&self, number: u64) {
        self.chosen
            .fetch_max(number, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The refusal that stands while no source of liveness sees the runtime
/// user's containers, until one sees a container of the Hub's that runs
/// (C134(1), C146(4), C149).
pub(super) const SOURCES_NONE: &str = "the Hub cannot see the runtime user's containers through \
     any source of liveness, and starts nothing on this backend until one sees a container it \
     starts as a test: `openseat-hub check` says which setting of its unit hides them";

/// How long a start waits for Podman to name the conmon pid and the cgroup
/// of a container it reports running, before the sources of liveness are
/// tested on what it shows (C134(1)), and how often it asks.
pub(crate) const PROOFS_WAIT: Duration = Duration::from_secs(5);
const PROOFS_STEP: Duration = Duration::from_millis(100);

/// Whether Podman reports the container running, by its status and its
/// flag both.
fn runs_now(found: &ContainerInspect) -> bool {
    found.state.running == Some(true) && found.state.status.as_deref() == Some("running")
}

/// Whether Podman names a conmon pid and a cgroup for the container.
fn has_proofs(found: &ContainerInspect) -> bool {
    found.state.conmon_pid.is_some_and(|pid| pid > 0)
        && found
            .state
            .cgroup_path
            .as_deref()
            .is_some_and(|p| !p.is_empty())
}

/// The kind's name.
pub const KIND: &str = "podman";

/// The labels an instance's container carries besides [`HUB_LABEL`] and
/// [`ROLE_LABEL`]: its metadata, read back by `list`.
pub const SPACE_LABEL: &str = "openseat.space";
pub const INSTANCE_LABEL: &str = "openseat.instance";
pub const VERSION_LABEL: &str = "openseat.version";
pub const SPEC_HASH_LABEL: &str = "openseat.spec-hash";
pub const STARTED_LABEL: &str = "openseat.started-at";
pub const USER_LABEL: &str = "openseat.user";

/// The log watcher (C96): every 2 s each log file over 16 MiB keeps its
/// last 16 MiB of data in a first generation, three generations at most.
pub const LOG_WATCH: Duration = Duration::from_secs(2);
pub const LOG_MAX_BYTES: u64 = 16 << 20;
pub const LOG_KEEP: u32 = 3;

/// How long the crossing of a bundle into the runtime's tree may take.
pub const BUNDLE_LIMIT: Duration = Duration::from_secs(300);

/// How long a space's removal may take, every step together.
pub const REMOVE_SPACE_LIMIT: Duration = Duration::from_secs(300);

/// What an instance's runtime waits after the stop signal when the Hub
/// itself does not stop it.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// The command that repairs Podman's state after the user manager
/// restarted (C79, C98).
pub const RECOVER: &str = "openseat-hub containers recover --print";

/// The note on a backend whose allowed network reached something (C92):
/// a start with `allow` is refused. Kept in the record's note, and found
/// there again when the record is taken (`establish_needed`).
pub const ALLOW_REFUSED: &str = "`allow` is refused on this backend";

/// The file in the Hub's data directory that holds the installation id
/// (C134(2)).
pub const INSTALLATION_FILE: &str = "podman-installation-id";

/// The value of [`HUB_LABEL`] on the probe containers of an
/// `openseat-hub check` run before the Hub's first start, when there is no
/// installation id yet (C137(5)): never foreign, and removed by the
/// housekeeping of every Hub once their maker is gone.
pub const CHECK_LABEL: &str = "hub-check";

/// What the kind is built from.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The entry's name.
    pub name: String,
    pub podman: PodmanConfig,
    /// `[[images]]`: the platforms, and the image maintenance runs in.
    pub images: Vec<ImageConfig>,
    pub layout: Layout,
    /// The Hub's keys directory (`server.keys_dir`), kept apart from the
    /// kind's trees (C89, C134(7)).
    pub keys_dir: PathBuf,
    /// What a bundle may hold (`limits.bundle_size`, `bundle_files`).
    pub bundle_limits: openseat_shim::Limits,
    /// Built for `openseat-hub check` (C134(4), (5)): the checks and the
    /// probes run, and nothing else: no maintenance starts and nothing is
    /// removed, the installation id is read and never made.
    pub observe: bool,
    /// What builds need of the server's configuration (4.3-G); its
    /// `backend` is `podman`.
    pub builds: crate::env::BuildSettings,
    /// The Hub's turns of builds, shared by every backend.
    pub slots: crate::env::BuildSlots,
    /// The limits of a build container (`builds.memory`, `builds.cpu`).
    pub build_limits: spec::Limits,
    /// What a run's output may hold (`limits.output_size`,
    /// `output_files`).
    pub output_limits: crate::runs::OutputLimits,
    /// The runner's `runs.log_limit`: the Hub keeps a run's log up to it
    /// and [`runs::RUN_LOG_MARGIN`] (C139(3)).
    pub run_log_limit: u64,
}

/// The limits of a build container from `[builds]`.
pub fn build_limits(builds: &openseat_types::config::BuildsConfig) -> spec::Limits {
    spec::Limits {
        memory_bytes: builds.memory.as_bytes(),
        cpu_quota: ((builds.cpu * spec::CPU_PERIOD as f64).round() as u64).max(1000),
        pids: 4096,
    }
}

/// The entry's part of the record's key (C134(5)): what of its settings,
/// and of its images, can change an answer of the probes. `volume_gids`
/// cannot, and is not in it: a Hub that was upgraded takes the record it
/// has (DL-18). Neither can an image's `rust`.
fn entry_text(podman: &PodmanConfig, images: &[self::ImageConfig]) -> String {
    // The names are those of the settings: the text is as it was.
    #[derive(Debug)]
    #[allow(dead_code)] // Read by `Debug` alone.
    struct ImageConfig<'a> {
        name: &'a str,
        reference: &'a str,
        python: &'a [openseat_types::config::Interpreter],
        r: &'a [openseat_types::config::Interpreter],
        tools: &'a BTreeMap<String, PathBuf>,
        r_platform: &'a Option<String>,
    }
    #[derive(Debug)]
    #[allow(dead_code)] // Read by `Debug` alone.
    struct PodmanConfig<'a> {
        socket: &'a Path,
        runtime_user: &'a str,
        space_uids: (u32, u32),
        build_uids: (u32, u32),
        api_timeout: openseat_types::units::Duration,
        accept_version: Option<&'a str>,
    }
    // Every key by name, so that a new one is decided on here.
    let self::PodmanConfig {
        socket,
        runtime_user,
        space_uids,
        build_uids,
        api_timeout,
        accept_version,
        volume_gids: _,
    } = podman;
    let entry = PodmanConfig {
        socket,
        runtime_user,
        space_uids: *space_uids,
        build_uids: *build_uids,
        api_timeout: *api_timeout,
        accept_version: accept_version.as_deref(),
    };
    let images: Vec<ImageConfig<'_>> = images
        .iter()
        .map(|image| {
            let self::ImageConfig {
                name,
                reference,
                python,
                r,
                rust: _,
                tools,
                r_platform,
            } = image;
            ImageConfig {
                name,
                reference,
                python,
                r,
                tools,
                r_platform,
            }
        })
        .collect();
    format!("{:?}", (entry, images))
}

/// The installation id's label value (C134(2)): `hub-` and the random id
/// kept in [`INSTALLATION_FILE`] in the Hub's data directory, made there
/// once when `make` (the serving Hub) and the file is not there. Read, it
/// must be 32 hexadecimal digits. The text of the data directory's path
/// plays no part.
pub fn installation_label(data_dir: &Path, make: bool) -> std::result::Result<String, String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = data_dir.join(INSTALLATION_FILE);
    let read = |path: &Path| -> std::result::Result<Option<String>, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let id = text.trim();
                if id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                    Ok(Some(format!("hub-{id}")))
                } else {
                    Err(format!(
                        "{} does not hold an installation id (32 hexadecimal digits)",
                        path.display()
                    ))
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("cannot read {}: {e}", path.display())),
        }
    };
    if let Some(label) = read(&path)? {
        return Ok(label);
    }
    if !make {
        return Err(format!(
            "{} is not there yet: the Hub makes it at its first start",
            path.display()
        ));
    }
    let id = crate::podman::transfer::random_hex()
        .map_err(|e| format!("cannot make an installation id: {e}"))?;
    // Made whole beside its place, synced, and linked into place without
    // replacing one there (C137(4)): a partial or empty file is never at
    // the place, and a second start in the same moment reads the first's.
    let beside = data_dir.join(format!(".{INSTALLATION_FILE}.{id}"));
    let made = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(&beside)?;
        file.write_all(format!("{id}\n").as_bytes())?;
        file.sync_all()
    })();
    let linked = made.and_then(|()| std::fs::hard_link(&beside, &path));
    let _ = std::fs::remove_file(&beside);
    match linked {
        Ok(()) => {
            // The directory's entry too.
            if let Ok(dir) = std::fs::File::open(data_dir) {
                let _ = dir.sync_all();
            }
            Ok(format!("hub-{id}"))
        }
        // Made meanwhile: that one holds.
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            read(&path)?.ok_or_else(|| format!("{} is there and empty", path.display()))
        }
        Err(e) => Err(format!("cannot make {}: {e}", path.display())),
    }
}

/// An examination of an image for programs that is not kept: what it found
/// all the same, or why it found nothing.
type UndecidedPrograms = std::result::Result<super::programs::ImagePrograms, (ErrorCode, String)>;

/// What the kind holds once established.
#[derive(Debug)]
struct Live {
    client: Client,
    info: Info,
    runtime: (u32, u32),
    maint: Arc<Maint>,
    service: ServiceLimits,
    setup: bool,
    /// The value of [`HUB_LABEL`] on every container of this Hub's.
    hub_label: String,
    /// The cgroup the runtime user's manager reports.
    manager_cgroup: Option<String>,
    /// The container id probes and self-tests run as.
    probe_id: u32,
}

/// What the kind declares, and what it was told.
#[derive(Debug)]
struct State {
    protections: Vec<ProtectionReport>,
    attempts: Option<Vec<ProbeCheck>>,
    kind_version: String,
    /// What `check` found that the operator should know.
    warnings: Vec<String>,
    /// Why `allow` is refused, when it is.
    allow_refused: Option<String>,
    /// The error of the last establishment that did not pass.
    refused: Option<Error>,
    /// The record `establish_needed` decided to take.
    adopted: Option<LastEstablished>,
    /// The peer's process id and start time.
    peer: Option<(i32, Option<u64>)>,
    /// The user manager restarted: said until the next establishment.
    peer_changed: Option<String>,
    /// The sources of liveness that saw a live container (C134(1)):
    /// `None` until one was tested.
    sources: Option<lifetime::Sources>,
    /// Whether one start may go through while no source sees (C149(1)),
    /// and whether a start tests the sources while they are untried
    /// (C150(3)).
    test: TestStart,
    /// Containers of the runtime user that carry the Hub's labels with
    /// another installation id (C134(2)), with the space each names.
    foreign: Vec<(String, Option<SpaceId>)>,
}

/// The one start that tests the sources of liveness: the one let through
/// while the kind refuses its runtime (C149(1)), and the one that goes
/// first while the sources are untried (C150(3)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TestStart {
    /// Under a refusal: no start goes through. With the sources untried:
    /// no start tests them now, and the next one does.
    Closed,
    /// The refusal was tried with nothing running: the next start is the
    /// test.
    Offered,
    /// A start is the test now. Under a refusal, every other start is
    /// refused; with the sources untried, every other start waits for it.
    Taken,
}

/// Held by the start that is the test of the sources of liveness
/// (C149(1), C150(3)). When the test ends without a verdict, nothing was
/// learned and nothing runs. Under a refusal, a container that ended
/// before it was tested gives the test to the next start; a start that
/// failed before its container ran does not, and the test is offered
/// again only by the next try of the refusal (C150(4)). With the sources
/// untried, the next start tests them. The starts that waited are woken
/// either way.
///
/// A guard that gave its verdict changes nothing more (C151(4)): the
/// test it finds taken when it is dropped is then another start's, let
/// through by a try of the refusal while this one still stopped its
/// container.
#[derive(Debug)]
struct TestGuard<'a> {
    state: &'a Mutex<State>,
    done: &'a tokio::sync::Notify,
    /// Whether the start's container was started.
    ran: std::sync::atomic::AtomicBool,
    /// Whether the test gave its verdict.
    decided: std::sync::atomic::AtomicBool,
}

impl TestGuard<'_> {
    /// The start's container was started.
    fn ran(&self) {
        self.ran.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// The test gave its verdict, and the state holds it.
    fn decided(&self) {
        self.decided
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // The starts that wait go on by the verdict now, not only when
        // this start is over (C152).
        self.done.notify_waiters();
    }
}

impl Drop for TestGuard<'_> {
    fn drop(&mut self) {
        if !self.decided.load(std::sync::atomic::Ordering::SeqCst) {
            let mut state = lock(self.state);
            if state.test == TestStart::Taken {
                let refused = state.sources.is_some_and(|s| s.none());
                let ran = self.ran.load(std::sync::atomic::Ordering::SeqCst);
                state.test = if refused && ran {
                    TestStart::Offered
                } else {
                    TestStart::Closed
                };
            }
        }
        self.done.notify_waiters();
    }
}

/// The containers C97 is deciding about.
#[derive(Debug, Default)]
struct Lifetimes {
    /// conmon's start time first seen, by container name.
    conmon: HashMap<String, u64>,
    /// Deleted with force since conmon was gone (or the manager
    /// restarted); lost once the scope is empty. Name to container id.
    ending: HashMap<String, String>,
    /// Marked for replacement: the manager restarted under them.
    replace: BTreeSet<String>,
    /// Being started now, with their space: housekeeping leaves them,
    /// and a space's removal waits for them.
    starting: BTreeMap<String, SpaceId>,
    /// Spaces whose removal is under way, with how many removals run:
    /// nothing of them starts until the last ends (C134(3)). A removed
    /// space may come back (a move to this backend after its remains were
    /// removed), so the mark ends with the removal.
    removing: BTreeMap<SpaceId, usize>,
    /// Spaces an operation of a move works on now (4.3-K): one at a time.
    moving: BTreeSet<SpaceId>,
    /// Spaces whose data is being counted before a move (C144(1)): the
    /// space still serves, so only the move's own operations wait for it.
    counting: BTreeSet<SpaceId>,
    /// Runs, builds and preparations of each space under way (C145(1),
    /// A3): taken under the lock a move's operation takes its hold with,
    /// before the note and the neutral form are looked at, so that one of
    /// the two always sees the other.
    working: BTreeMap<SpaceId, usize>,
    /// For tests: the Hub's next removals of a move's neutral form stop
    /// after this many entries, as one cut off by a stop or its bound.
    cut_hub_removal: Option<u64>,
    /// The host id each instance's socket belongs to.
    owners: HashMap<InstanceId, u32>,
    /// Each container's cgroup as Podman reported it, checked below the
    /// manager's, and whether the kind read its scope there (C134(1)).
    cgroups: HashMap<String, (String, bool)>,
    /// The kills for memory the Hub read in each running container's
    /// scope (`memory.events`), by name.
    oom: HashMap<String, u64>,
}

/// The backend.
pub struct PodmanBackend {
    settings: Settings,
    host: Host,
    records: Arc<dyn Records>,
    state: Mutex<State>,
    live: Mutex<Option<Arc<Live>>>,
    lifetimes: Mutex<Lifetimes>,
    /// The first deadlines the Hub named for instances it is about to
    /// start; the start writes the file before the container is made (C75).
    first_deadlines: Mutex<BTreeMap<String, Duration>>,
    establishing: tokio::sync::Mutex<()>,
    housekeeping: tokio::sync::Mutex<()>,
    /// What keeps the keep tag of each image id a start chose or the pass
    /// removes (C148(3)): no lock of the whole backend is held across a
    /// runtime call (C147(2)). An image that is gone loses its entry.
    keeps: Mutex<BTreeMap<String, Arc<ImageKeep>>>,
    /// Counts the choices of image ids by starts and the passes of the
    /// keep tags, in one order: a pass removes no tag of an id a start
    /// chose after the pass began to read the ids needed (I13).
    keep_order: std::sync::atomic::AtomicU64,
    /// How many keep tags of this installation the pass began to remove:
    /// a start whose look at its image came before one looks again
    /// (C148(3)).
    untags: std::sync::atomic::AtomicU64,
    /// Held while the images are examined (IF5).
    examining: tokio::sync::Mutex<()>,
    /// Whether the keep tags this installation did not add were named in
    /// the log (once).
    foreign_tags_said: std::sync::atomic::AtomicBool,
    /// Whether an empty list of the ids needed was said in the log (once).
    empty_said: std::sync::atomic::AtomicBool,
    watcher: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Wakes the starts that wait while another start tests the untried
    /// sources of liveness (C150(3)).
    test_done: tokio::sync::Notify,
    /// The probe containers counted (C134(6)).
    probes: Mutex<establish::ProbeBook>,
    /// The identity this object's probe containers carry.
    maker: String,
    /// The builds under way (4.3-G).
    builds: Arc<build::Builds>,
    volumes: volumes::State,
    /// `check --again` (C138(6)): every image id is examined again.
    examine_again: std::sync::atomic::AtomicBool,
    /// Why self-tests of images decided nothing.
    undecided_images: Mutex<images::Remembered<String>>,
    /// What examinations of images for programs said that decided nothing.
    undecided_programs: Mutex<images::Remembered<UndecidedPrograms>>,
    /// The ids whose configuration now differs from their record, said
    /// once in this process (C138(4)).
    said: Mutex<BTreeSet<String>>,
    /// The log servers of the runs this object serves (4.3-H).
    run_logs: Mutex<HashMap<openseat_types::id::RunId, runs::LogServer>>,
}

impl std::fmt::Debug for PodmanBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PodmanBackend")
            .field("name", &self.settings.name)
            .finish_non_exhaustive()
    }
}

impl Drop for PodmanBackend {
    fn drop(&mut self) {
        if let Some(task) = lock(&self.watcher).take() {
            task.abort();
        }
        // A Hub that goes away stops listening for its runs' logs; the
        // next one listens again (C136(2)).
        for (_, server) in lock(&self.run_logs).drain() {
            server.task.abort();
        }
    }
}

/// The refusal of a start whose instance id is held already.
fn id_in_use(id: &InstanceId) -> Error {
    Error::new(
        ErrorCode::BackendRuntimeRefused,
        format!("the instance id `{id}` is in use on this backend: an id is used once"),
    )
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The container of an instance.
pub fn container_name(id: &InstanceId) -> String {
    format!("openseat-{id}")
}

/// The log file of a container, in the kind's `logs`.
pub fn log_name(container: &str) -> String {
    format!("{container}.log")
}

/// The image's own `PATH` and `LANG` (C93).
pub fn image_env(env: &[String]) -> ImageEnv {
    let get = |key: &str| {
        env.iter()
            .find_map(|e| e.strip_prefix(key)?.strip_prefix('='))
            .map(str::to_owned)
    };
    ImageEnv {
        path: get("PATH").unwrap_or_else(|| {
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()
        }),
        lang: get("LANG"),
    }
}

/// Puts the container's paths in place of the Hub's: each pair is a
/// prefix of the Hub's and the container's path for it; a prefix counts
/// only where it ends a path or is followed by `/`.
pub fn translate(pairs: &[(String, String)], text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    'next: while !rest.is_empty() {
        for (from, to) in pairs {
            if from.is_empty() {
                continue;
            }
            if let Some(after) = rest.strip_prefix(from.as_str())
                && (after.is_empty() || after.starts_with('/'))
            {
                out.push_str(to);
                rest = after;
                continue 'next;
            }
        }
        let mut chars = rest.chars();
        if let Some(c) = chars.next() {
            out.push(c);
        }
        rest = chars.as_str();
    }
    out
}

/// The size of an instance's `/tmp`: a quarter of its memory, from 1 MiB
/// to 1 GiB; it counts in the memory limit (C80).
pub fn tmp_bytes(memory: u64) -> u64 {
    (memory / 4).clamp(1 << 20, 1 << 30)
}

fn api_code(e: &ApiError) -> ErrorCode {
    match e {
        ApiError::Unavailable(_) | ApiError::Timeout { .. } | ApiError::LeftOver { .. } => {
            ErrorCode::BackendRuntimeUnavailable
        }
        ApiError::ImageUnusable(_) => ErrorCode::BackendImageUnusable,
        _ => ErrorCode::BackendRuntimeRefused,
    }
}

impl PodmanBackend {
    /// The kind on `host`, with the records the space ids are kept in.
    pub fn new(settings: Settings, host: Host, records: Arc<dyn Records>) -> PodmanBackend {
        PodmanBackend {
            host,
            records,
            state: Mutex::new(State {
                protections: establish::pending(
                    "not established yet; `openseat-hub check` probes each protection",
                ),
                attempts: None,
                kind_version: String::new(),
                warnings: Vec::new(),
                allow_refused: None,
                refused: None,
                adopted: None,
                peer: None,
                peer_changed: None,
                sources: None,
                test: TestStart::Closed,
                foreign: Vec::new(),
            }),
            live: Mutex::new(None),
            lifetimes: Mutex::new(Lifetimes::default()),
            first_deadlines: Mutex::new(BTreeMap::new()),
            establishing: tokio::sync::Mutex::new(()),
            housekeeping: tokio::sync::Mutex::new(()),
            keeps: Mutex::new(BTreeMap::new()),
            keep_order: std::sync::atomic::AtomicU64::new(0),
            untags: std::sync::atomic::AtomicU64::new(0),
            examining: tokio::sync::Mutex::new(()),
            foreign_tags_said: std::sync::atomic::AtomicBool::new(false),
            empty_said: std::sync::atomic::AtomicBool::new(false),
            watcher: Mutex::new(None),
            test_done: tokio::sync::Notify::new(),
            probes: Mutex::new(establish::ProbeBook::default()),
            maker: maint::new_maker(),
            builds: Arc::new(build::Builds::default()),
            volumes: volumes::State::default(),
            examine_again: std::sync::atomic::AtomicBool::new(false),
            undecided_images: Mutex::default(),
            undecided_programs: Mutex::default(),
            said: Mutex::new(BTreeSet::new()),
            run_logs: Mutex::new(HashMap::new()),
            settings,
        }
    }

    /// The installed host's kind.
    pub fn installed(settings: Settings, records: Arc<dyn Records>) -> PodmanBackend {
        PodmanBackend::new(settings, Host::installed(), records)
    }

    fn name(&self) -> &str {
        &self.settings.name
    }

    fn live(&self) -> Result<Arc<Live>> {
        if let Some(live) = lock(&self.live).clone() {
            return Ok(live);
        }
        Err(lock(&self.state).refused.clone().unwrap_or_else(|| {
            Error::new(
                ErrorCode::BackendRuntimeUnavailable,
                format!(
                    "the backend `{}` is not established yet: nothing starts on it until its \
                     checks have passed",
                    self.name()
                ),
            )
        }))
    }

    /// A failed call of the API as the Hub reports it. After a restart of
    /// the user manager, the command that repairs Podman's state is named.
    fn api_error(&self, what: &str, e: &ApiError) -> Error {
        let code = api_code(e);
        let mut text = format!("{what}: {e}");
        if code == ErrorCode::BackendRuntimeUnavailable && lock(&self.state).peer_changed.is_some()
        {
            text.push_str(&format!(
                ". The runtime user's manager restarted; if Podman does not answer again, root \
                 runs what `{RECOVER}` prints"
            ));
        }
        Error::new(code, text)
    }

    /// `backend.image_missing` for an image the runtime does not hold
    /// (§5, piece 4.3-I): nothing is pulled. Said only on the image's own
    /// "not found" (C141(3)). An image id is said absent to the records,
    /// so that its spaces show `platform_changed` with `image_missing`
    /// until an inspect or a start finds it again.
    pub(super) fn image_gone(&self, image: &str) -> Error {
        if super::images::is_image_id(image) {
            self.records
                .note_images(&self.settings.name, &[image.to_owned()], &[]);
        }
        Error::new(
            ErrorCode::BackendImageMissing,
            format!(
                "the image {image} is not in the runtime user's storage, and nothing is pulled. \
                 Load it again as the runtime user, or rebuild the space onto a current image \
                 with `openseat admin rebuild --image <name>`"
            ),
        )
    }

    /// The image id was found: a mark of it absent is cleared at once
    /// (C141(3)).
    pub(super) fn image_here(&self, image: &str) {
        if super::images::is_image_id(image) {
            self.records
                .note_images(&self.settings.name, &[], &[image.to_owned()]);
        }
    }

    /// What a start reads before it looks at its image, for
    /// [`Self::keep_now`]: whether a keep tag was removed since.
    pub(super) fn keep_seen(&self) -> u64 {
        self.untags.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The entry of the image id `image` (C148(3)).
    fn image_keep(&self, image: &str) -> Arc<ImageKeep> {
        Arc::clone(lock(&self.keeps).entry(image.to_owned()).or_default())
    }

    /// Adds this installation's keep tag of the image `found` now when it
    /// is missing (C141(1), C144(2), C147(2)): when an environment is
    /// built on it, and at each start of an instance or a run on it, so
    /// that `podman image prune` leaves it from the moment it is chosen.
    /// `seen` is [`Self::keep_seen`] from before the look `found`.
    ///
    /// The decision is made under the image's own lock, for reading, which
    /// the pass takes for writing to remove the image's tag (C148(3)): the
    /// look decides when no tag was removed since it, and otherwise the
    /// image is looked at again under the lock; a tag missing is added,
    /// also one the runtime lost (an `untag` behind the Hub's back,
    /// C145(2)), at most one tag call for an image at a time. The lock is
    /// returned, and the caller holds it until what it starts exists: a
    /// tag cannot go between the look and the start. Starts share it; the
    /// pass does not wait for it, and leaves the tag of an image a start
    /// holds. An image that is gone is `backend.image_missing`. A tag that
    /// cannot be added fails the start, the run or the build with
    /// `backend.runtime_unavailable` before anything was made, which the
    /// caller may repeat: an id that is not kept could be pruned under a
    /// version (C141(1)). `check` adds nothing.
    async fn keep_now(
        &self,
        live: &Live,
        found: &api::ImageInspect,
        seen: u64,
    ) -> Result<Option<tokio::sync::OwnedRwLockReadGuard<()>>> {
        use super::images as img;
        use std::sync::atomic::Ordering;
        let image = found.id.as_str();
        if self.settings.observe || !img::is_image_id(image) {
            return Ok(None);
        }
        let wanted = img::keep_tag(&live.hub_label, image);
        let keep = self.image_keep(image);
        let held = Arc::clone(&keep.held).read_owned().await;
        // Chosen now: a pass that began to read the ids needed before
        // this removes no tag of it (I13).
        keep.choose(self.keep_order.fetch_add(1, Ordering::SeqCst) + 1);
        let tagged = if self.keep_seen() == seen {
            found.repo_tags.contains(&wanted)
        } else {
            // A tag was removed since the look: the image is looked at
            // again, under the lock.
            match live.client.image_inspect(image).await {
                Ok(again) => again.repo_tags.contains(&wanted),
                Err(ApiError::Status { code: 404, .. }) => return Err(self.image_gone(image)),
                // Not known: asked for.
                Err(_) => false,
            }
        };
        if tagged {
            return Ok(Some(held));
        }
        let _tagging = keep.tagging.lock().await;
        match live
            .client
            .tag(image, &img::keep_repo(&live.hub_label), image)
            .await
        {
            Ok(()) => Ok(Some(held)),
            Err(ApiError::Status { code: 404, .. }) => Err(self.image_gone(image)),
            // Before anything is made: marked so, a run is tried again
            // and an instance's start is no crash (C147(1)).
            Err(e) => Err(crate::error::mark_not_started(Error::new(
                ErrorCode::BackendRuntimeUnavailable,
                format!(
                    "{}; nothing was started, so that the image is never used without its \
                     keep tag. Asked again, the step may go on",
                    self.api_error(
                        &format!("the keep tag of the image {image} cannot be added now"),
                        &e
                    )
                    .message
                ),
            ))),
        }
    }

    /// The error of a create that failed. A `404` is not taken as the
    /// image's (libpod answers it for other things a create names too):
    /// the image is inspected, and only its own "not found" makes it
    /// missing (C141(3)).
    pub(super) async fn create_error(
        &self,
        client: &api::Client,
        what: &str,
        plan: &crate::podman::spec::ContainerPlan,
        e: &ApiError,
    ) -> Error {
        if let ApiError::Status { code: 404, .. } = e {
            match client.image_inspect(&plan.image_id).await {
                Err(ApiError::Status { code: 404, .. }) => {
                    let mut gone = self.image_gone(&plan.image_id);
                    gone.message = format!("{what}: {}", gone.message);
                    return gone;
                }
                Ok(_) => self.image_here(&plan.image_id),
                Err(_) => {}
            }
        }
        self.api_error(what, e)
    }

    fn maint_error(&self, what: &str, e: MaintError) -> Error {
        match e {
            MaintError::Busy { why, detail } => {
                tracing::info!(backend = %self.name(), "{what}: busy ({detail})");
                crate::error::busy(what, format!("{what}: {why}"))
            }
            MaintError::Api(e) => self.api_error(what, &e),
            MaintError::Transfer(TransferError::Io(e)) => io_error(what, &e),
            e @ (MaintError::TimedOut { .. }
            | MaintError::OutOfTime { .. }
            | MaintError::LeftOver { .. }) => {
                Error::new(ErrorCode::BackendRuntimeUnavailable, format!("{what}: {e}"))
            }
            e => Error::new(ErrorCode::BackendRuntimeRefused, format!("{what}: {e}")),
        }
    }

    /// `openseat-hub detect-interpreters --image <name>` (§4, piece
    /// 4.3-I): a self-test container in the image of the `[[images]]`
    /// entry `name` tries each usual interpreter and tool
    /// ([`super::images::detect_args`]) and says what ran, as a starting
    /// list for the entry. Made like a self-test: no network, the probes'
    /// id, its own runtime directory and log. Nothing is pulled: an image
    /// the runtime does not hold is `backend.image_missing`; a name no
    /// entry has is `backend.image_unknown`. Needs an established backend.
    /// Within [`super::images::detect_bounds`]: a container that meets the
    /// wait or the bound of its answer is `backend.image_unusable` naming
    /// that bound (C141(6)).
    pub async fn detect_in_image(&self, name: &str) -> Result<(String, super::images::Detected)> {
        self.detect_in_image_within(name, super::images::detect_bounds())
            .await
    }

    /// [`Self::detect_in_image`] within `bounds`.
    pub async fn detect_in_image_within(
        &self,
        name: &str,
        bounds: super::images::Bounds,
    ) -> Result<(String, super::images::Detected)> {
        use super::images as img;
        let live = self.live()?;
        let Some(entry) = self.settings.images.iter().find(|i| i.name == name) else {
            let names: Vec<&str> = self
                .settings
                .images
                .iter()
                .map(|i| i.name.as_str())
                .collect();
            return Err(Error::new(
                ErrorCode::BackendImageUnknown,
                format!(
                    "no `[[images]]` entry is named `{}`; the entries are: {}",
                    name.escape_default(),
                    names.join(", ")
                ),
            ));
        };
        let found = live
            .client
            .image_inspect(&entry.reference)
            .await
            .map_err(|e| match e {
                ApiError::Status { code: 404, .. } => Error::new(
                    ErrorCode::BackendImageMissing,
                    format!(
                        "`{}` is not in the runtime user's image storage, and nothing is \
                         pulled. Load or build it as the runtime user first",
                        entry.reference
                    ),
                ),
                e => self.api_error("cannot inspect the image", &e),
            })?;
        api::check_image(&found).map_err(|e| self.api_error("the image", &e))?;
        let test = self.self_test(&live);
        let answer = match test
            .run_bounded(
                &found.id,
                image_env(&found.config.env),
                img::detect_args,
                bounds,
            )
            .await
        {
            Ok(img::Bounded::Answer((answer, _))) => answer,
            Ok(img::Bounded::WaitEnded) => {
                return Err(Error::new(
                    ErrorCode::BackendImageUnusable,
                    format!(
                        "the container that looks in the image did not end within its wait of \
                         {} s: a program it tried did not answer, or the image is slow to \
                         start; nothing was found",
                        bounds.wait.as_secs()
                    ),
                ));
            }
            Ok(img::Bounded::TooLarge) => {
                return Err(Error::new(
                    ErrorCode::BackendImageUnusable,
                    format!(
                        "the answer of the container that looks in the image is larger than \
                         its bound of {} bytes: the programs it tried print too much; nothing \
                         was found",
                        bounds.answer_bytes
                    ),
                ));
            }
            Err(Undecided::Unavailable(why)) => {
                return Err(Error::new(ErrorCode::BackendRuntimeUnavailable, why));
            }
            Err(Undecided::Refused(why) | Undecided::Failed(why)) => {
                return Err(Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    format!("the container that looks in the image could not run: {why}"),
                ));
            }
        };
        let Some(answer) = answer else {
            return Err(Error::new(
                ErrorCode::BackendImageUnusable,
                "the container that looks in the image gave no answer: the Hub's shim does not \
                 run in it (the image needs a C library the shim runs with)",
            ));
        };
        let mut detected = img::detected(&answer);
        // The toolchains, in a container of their own: what goes wrong there
        // takes nothing from what was found.
        let arch = std::env::consts::ARCH;
        let cargos = super::programs::DETECT_CARGOS;
        match self
            .self_test(&live)
            .run_raw(
                &found.id,
                image_env(&found.config.env),
                |log_in| super::programs::args(log_in, &cargos.map(Path::new), arch),
                super::programs::bounds(cargos.len()),
            )
            .await
        {
            Ok(img::Bounded::Answer(ended)) => match super::programs::detected(&ended) {
                Ok(found) => (detected.rust, detected.rustups) = found,
                Err(why) => detected.rust_unknown = Some(why),
            },
            Ok(img::Bounded::TooLarge) => {
                detected.rust_unknown = Some("the container's answer is too large".to_owned());
            }
            Ok(img::Bounded::WaitEnded) => {
                detected.rust_unknown = Some("the container did not end in time".to_owned());
            }
            Err(Undecided::Unavailable(why) | Undecided::Refused(why) | Undecided::Failed(why)) => {
                detected.rust_unknown = Some(why);
            }
        }
        Ok((found.id, detected))
    }

    /// Where a path the Hub names in an instance's spec is for that
    /// instance: the container's path for it ([`translate`] with the
    /// instance's pairs), which is also the host's, as every mount is at
    /// the same path inside as outside (§3 "Paths"). The bundle is the
    /// instance's own copy, `data/bundles/<space>/<instance>` in the kind's
    /// data root. The conformance suite asks this for the working
    /// directory, the runtime directory and the socket.
    pub fn path_in_instance(&self, spec: &InstanceSpec, path: &Path) -> PathBuf {
        PathBuf::from(translate(&self.pairs(spec), &path.to_string_lossy()))
    }

    /// The pairs of [`translate`] for one instance.
    fn pairs(&self, spec: &InstanceSpec) -> Vec<(String, String)> {
        let id = &spec.instance_id;
        let trees = &self.host.trees;
        let text = |p: &Path| p.to_string_lossy().into_owned();
        let mut pairs = vec![
            (
                text(&self.settings.layout.instance_run_dir(id)),
                format!("{RUN_ROOT}/i/{id}"),
            ),
            (
                text(&self.settings.layout.hub_socket_dir(id)),
                format!("{RUN_ROOT}/h/{id}"),
            ),
            (
                text(&trees.run_i.join(id.as_str())),
                format!("{RUN_ROOT}/i/{id}"),
            ),
            (
                text(&trees.run_h.join(id.as_str())),
                format!("{RUN_ROOT}/h/{id}"),
            ),
            (
                text(&spec.space_data_path),
                Tree::Space(spec.space_id)
                    .path()
                    .to_string_lossy()
                    .into_owned(),
            ),
            (
                text(&spec.bundle_path),
                format!("{DATA_ROOT}/data/bundles/{}/{id}", spec.space_id),
            ),
        ];
        if let Some(key) = env_key(&spec.env_path) {
            pairs.push((text(&spec.env_path), format!("{DATA_ROOT}/data/envs/{key}")));
        }
        // The longest first, so that a path inside another is found.
        pairs.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
        pairs
    }

    /// The container's plan for an instance.
    #[allow(clippy::too_many_arguments)]
    fn instance_plan(
        &self,
        spec: &InstanceSpec,
        hub_label: &str,
        image: &str,
        image_env: ImageEnv,
        uid: u32,
        socket_dir: bool,
    ) -> ContainerPlan {
        let id = &spec.instance_id;
        let pairs = self.pairs(spec);
        let name = container_name(id);
        let run = format!("{RUN_ROOT}/i/{id}");
        let log = format!("{DATA_ROOT}/logs/{}", log_name(&name));
        let same = |path: String, writable: bool| Mount {
            source: path.clone().into(),
            target: path.into(),
            writable,
        };
        let mut mounts = vec![
            same(run.clone(), true),
            same(
                format!("{DATA_ROOT}/data/bundles/{}/{id}", spec.space_id),
                false,
            ),
            same(
                Tree::Space(spec.space_id)
                    .path()
                    .to_string_lossy()
                    .into_owned(),
                true,
            ),
            same(log.clone(), true),
        ];
        if socket_dir {
            mounts.push(same(format!("{RUN_ROOT}/h/{id}"), false));
        }
        if let Some(key) = env_key(&spec.env_path) {
            mounts.push(same(format!("{DATA_ROOT}/data/envs/{key}"), false));
        }
        let mut labels = BTreeMap::from([
            (HUB_LABEL.to_owned(), hub_label.to_owned()),
            (SPACE_LABEL.to_owned(), spec.space_id.to_string()),
            (INSTANCE_LABEL.to_owned(), id.to_string()),
            (VERSION_LABEL.to_owned(), spec.version_id.to_string()),
            (SPEC_HASH_LABEL.to_owned(), spec.metadata.spec_hash.clone()),
            (
                STARTED_LABEL.to_owned(),
                spec.metadata.started_at.to_string(),
            ),
        ]);
        if let Some(user) = &spec.metadata.user_id {
            labels.insert(USER_LABEL.to_owned(), user.to_string());
        }
        let mut shim_args: Vec<String> = [
            "exec",
            "--env",
            &format!("{run}/{}", rundir::ENV_FILE),
            "--log",
            &log,
            "--exit",
            &format!("{run}/{}", rundir::EXIT_FILE),
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        // The moving deadline of an instance of a space that one node
        // holds (C75, piece 5.2d3): read by the shim from the Hub socket
        // directory, which the container sees read-only, so that the
        // workload cannot remove it. No file is no deadline.
        if socket_dir {
            shim_args.push("--deadline-file".to_owned());
            shim_args.push(format!("{RUN_ROOT}/h/{id}/{}", runs::DEADLINE_FILE));
        }
        shim_args.push("--".to_owned());
        shim_args.extend(spec.command.iter().map(|w| translate(&pairs, w)));
        let limits = spec::Limits::from_spec(&spec.limits);
        ContainerPlan {
            role: Role::Instance,
            name,
            image_id: image.to_owned(),
            user: (uid, uid),
            work_dir: PathBuf::from(translate(&pairs, &spec.workdir.to_string_lossy())),
            image_env,
            mounts,
            volumes: Default::default(),
            tmp_bytes: tmp_bytes(limits.memory_bytes),
            limits,
            network: match spec.network {
                Network::Allow => Net::Pasta,
                Network::Deny => Net::None,
            },
            labels,
            shim_args,
            stop_timeout: STOP_TIMEOUT,
            capabilities: Vec::new(),
        }
    }

    /// The space's container-side id and host id, given to it now if it
    /// has none.
    async fn space_ids(&self, live: &Live, space: SpaceId) -> Result<(u32, u32)> {
        let uid = ids::allocate(&*self.records, space, self.settings.podman.space_uids).await?;
        let host = ids::host_id(&live.info.host.id_mappings.uidmap, uid).ok_or_else(|| {
            Error::new(
                ErrorCode::BackendRuntimeRefused,
                format!("the runtime's id mapping does not hold the space's id {uid}"),
            )
        })?;
        Ok((uid, host))
    }

    /// The host id an instance's socket must belong to: the space's, from
    /// its container's labels and the records.
    async fn owner(&self, live: &Live, instance: &InstanceRef) -> Result<u32> {
        if let Some(uid) = lock(&self.lifetimes).owners.get(&instance.instance_id) {
            return Ok(*uid);
        }
        let name = container_name(&instance.instance_id);
        let found = match live.client.inspect(&name).await {
            Ok(found) => found,
            Err(ApiError::Status { code: 404, .. }) => return Err(unknown_instance(instance)),
            Err(e) => return Err(self.api_error("cannot look the instance up", &e)),
        };
        let space: SpaceId = found
            .config
            .labels
            .get(SPACE_LABEL)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| unknown_instance(instance))?;
        let uid = self
            .records
            .container_uid(space)
            .await?
            .ok_or_else(|| unknown_instance(instance))?;
        let host = ids::host_id(&live.info.host.id_mappings.uidmap, uid)
            .ok_or_else(|| unknown_instance(instance))?;
        lock(&self.lifetimes)
            .owners
            .insert(instance.instance_id.clone(), host);
        Ok(host)
    }

    /// The peer of the runtime's socket now.
    async fn peer_now(&self, runtime_uid: u32) -> Option<(i32, Option<u64>)> {
        let socket = &self.settings.podman.socket;
        let dir = socket_dir(socket);
        let name = socket.file_name()?.to_str()?;
        let stream = connect::connect(dir, name, Owner::Uid(runtime_uid))
            .await
            .ok()?;
        let cred = rustix::net::sockopt::socket_peercred(&stream).ok()?;
        let pid = cred.pid.as_raw_nonzero().get();
        let start = lifetime::read_process(&self.host.proc_root, i64::from(pid), None)
            .map(|seen| seen.start_time);
        Some((pid, start))
    }

    /// Compares the peer with the one recorded: another process, or the
    /// same pid with another start time, is a restart of the user manager
    /// (C79): every instance is marked for replacement, each confirmed gone
    /// by C97 before it is replaced, and a warning is shown until the next
    /// establishment.
    async fn compare_peer(&self, client: &Client, hub_label: &str, now: (i32, Option<u64>)) {
        let before = lock(&self.state).peer;
        let changed = match before {
            Some((pid, start)) => {
                pid != now.0 || (start.is_some() && now.1.is_some() && start != now.1)
            }
            None => false,
        };
        lock(&self.state).peer = Some(now);
        if !changed {
            return;
        }
        let warning = format!(
            "the runtime user's manager restarted (the socket's peer is another process than \
             before): every container it held is gone with it. Each instance is replaced once \
             its scope is confirmed empty. If Podman does not answer, root runs what `{RECOVER}` \
             prints"
        );
        tracing::warn!(backend = %self.name(), "{warning}");
        let names: Vec<String> = match client.list(HUB_LABEL, hub_label).await {
            Ok(listed) => listed
                .iter()
                .filter(|c| c.labels.get(ROLE_LABEL).map(String::as_str) == Some("instance"))
                .filter_map(|c| {
                    c.names
                        .first()
                        .map(|n| n.trim_start_matches('/').to_owned())
                })
                .collect(),
            Err(_) => Vec::new(),
        };
        lock(&self.lifetimes).replace.extend(names);
        lock(&self.state).peer_changed = Some(warning);
    }

    /// The image maintenance and the probes run in: the first of the
    /// configured images that Podman holds and that may be used.
    async fn maint_image(&self, client: &Client) -> std::result::Result<MaintImage, Refusal> {
        let mut why = Vec::new();
        for image in &self.settings.images {
            match client.image_inspect(&image.reference).await {
                Ok(found) => match api::check_image(&found) {
                    Ok(()) => {
                        return Ok(MaintImage {
                            id: found.id.clone(),
                            env: image_env(&found.config.env),
                        });
                    }
                    Err(e) => why.push(format!("{}: {e}", image.name)),
                },
                Err(e @ (ApiError::Unavailable(_) | ApiError::Timeout { .. })) => {
                    return Err(Refusal::Unavailable(e.to_string()));
                }
                Err(e) => why.push(format!("{}: {e}", image.name)),
            }
        }
        Err(Refusal::Refused(if why.is_empty() {
            "no [[images]] entry is configured: the kind runs its maintenance and its probes in \
             the first configured image"
                .to_owned()
        } else {
            format!(
                "no configured image can be used ({}); build or load one as the runtime user",
                why.join("; ")
            )
        }))
    }

    /// Sets every protection pending with `error`'s reason, and keeps the
    /// error for what asks later.
    fn not_established(&self, error: &Error) {
        let mut state = lock(&self.state);
        state.protections = establish::pending(&format!(
            "the backend could not be established: {}",
            error.message
        ));
        state.attempts = None;
        state.refused = Some(error.clone());
        *lock(&self.live) = None;
    }

    /// The key of the record (C134(5)): everything that could change an
    /// answer of the probes. Podman's and the set-up's versions in words,
    /// then a digest of the set-up's files, the entry's configuration and
    /// its images, the host's addresses and the user manager's start (its
    /// unit's start time, and the boot it is in). `None` when a part
    /// cannot be read: then no record is taken.
    async fn record_key(&self, checked: &check::Checked) -> Option<String> {
        use sha2::Digest;
        let mut digest = sha2::Sha256::new();
        for (name, bytes) in self.record_parts(checked).await? {
            digest.update((name.len() as u64).to_le_bytes());
            digest.update(name.as_bytes());
            digest.update((bytes.len() as u64).to_le_bytes());
            digest.update(&bytes);
        }
        let hex: String = digest
            .finalize()
            .iter()
            .take(8)
            .map(|b| format!("{b:02x}"))
            .collect();
        Some(format!(
            "{KIND} {}; setup {}; inputs {hex}",
            checked.info.version.version, checked.setup_version
        ))
    }

    /// The parts of [`PodmanBackend::record_key`]'s digest, by name.
    async fn record_parts(&self, checked: &check::Checked) -> Option<Vec<(&'static str, Vec<u8>)>> {
        let mut parts = Vec::new();
        for (name, path) in [
            ("setup", &self.host.setup_file),
            ("containers.conf", &self.host.containers_conf),
            ("mounts", &self.host.mounts_file),
            ("seccomp", &self.host.seccomp),
        ] {
            parts.push((name, std::fs::read(path).ok()?));
        }
        parts.push((
            "entry",
            entry_text(&self.settings.podman, &self.settings.images).into_bytes(),
        ));
        let mut addresses = (self.host.addresses)().ok()?;
        addresses.sort();
        addresses.dedup();
        parts.push(("addresses", format!("{addresses:?}").into_bytes()));
        let manager = format!("user@{}.service", checked.runtime.0);
        let started = (self.host.show)(manager, "ExecMainStartTimestampMonotonic")
            .await
            .ok()?;
        parts.push(("manager", started.into_bytes()));
        parts.push(("boot", std::fs::read(&self.host.boot_id).ok()?));
        Some(parts)
    }

    /// The inputs of the record's key as this object reads them now, each
    /// by its name with a digest of its content (16 hexadecimal digits) and
    /// its length, or why they cannot be read: what a test prints when two
    /// keys differ.
    pub async fn record_inputs(&self) -> std::result::Result<Vec<String>, String> {
        use sha2::Digest;
        let checked = check::run(&self.host, &self.settings.podman)
            .await
            .map_err(|e| format!("the checks do not pass: {e:?}"))?;
        let parts = self
            .record_parts(&checked)
            .await
            .ok_or("a part of the key cannot be read")?;
        let mut out = vec![format!(
            "versions: podman {}; setup {}",
            checked.info.version.version, checked.setup_version
        )];
        out.extend(parts.into_iter().map(|(name, bytes)| {
            let hex: String = sha2::Sha256::digest(&bytes)
                .iter()
                .take(8)
                .map(|b| format!("{b:02x}"))
                .collect();
            format!("{name}: {hex} ({} bytes)", bytes.len())
        }));
        Ok(out)
    }

    /// The containers of the runtime user that carry the Hub's labels with
    /// another installation id (C134(2)).
    async fn find_foreign(
        &self,
        client: &Client,
        hub_label: &str,
    ) -> std::result::Result<Vec<(String, Option<SpaceId>)>, ApiError> {
        Ok(client
            .list_all()
            .await?
            .iter()
            .filter(|c| c.labels.keys().any(|k| k.starts_with(spec::LABEL_PREFIX)))
            .filter(|c| c.labels.get(HUB_LABEL).map(String::as_str) != Some(hub_label))
            // A probe of `check` before the first start is no other
            // installation's (C137(5)).
            .filter(|c| c.labels.get(HUB_LABEL).map(String::as_str) != Some(CHECK_LABEL))
            .map(|c| {
                (
                    shown_name(c),
                    c.labels.get(SPACE_LABEL).and_then(|s| s.parse().ok()),
                )
            })
            .collect())
    }

    /// The sources of liveness that see the container `found` (C134(1)).
    fn sources_on(
        &self,
        found: &ContainerInspect,
        runtime_uid: u32,
        manager: Option<&str>,
    ) -> (lifetime::Sources, Vec<String>) {
        lifetime::test_sources(&lifetime::Probe {
            proc_root: &self.host.proc_root,
            cgroup_root: &self.host.cgroup_root,
            signal: &self.host.signal,
            runtime_uid,
            conmon_pid: found.state.conmon_pid,
            cgroup_path: found.state.cgroup_path.as_deref().filter(|p| !p.is_empty()),
            manager_cgroup: manager,
        })
    }

    /// The entry's volumes on this host, looked at anew: where they are and
    /// the ids of their groups, or why there are none and what to do.
    pub async fn volumes_here(&self) -> std::result::Result<check::Volumes, String> {
        let wanted = check::VolumesWanted {
            backend: self.settings.name.clone(),
            data_dir: self.settings.layout.data_dir().to_path_buf(),
            keys_dir: self.settings.keys_dir.clone(),
            volumes_dir: self.settings.layout.volumes_dir(),
        };
        check::volumes(&self.host, &self.settings.podman, &wanted).await
    }

    async fn establish_inner(&self) -> Result<Capabilities> {
        let _one = self.establishing.lock().await;
        let refusal = |r: Refusal| r.to_error(&self.settings.name);
        let mut checked = check::run(&self.host, &self.settings.podman)
            .await
            .map_err(refusal)?;
        // One line of the backend's note, at start, in `check` and in
        // `admin status` (DL-18, DL-19); nothing else is refused for it.
        if let Err(why) = self.volumes_here().await {
            checked.warnings.push(format!(
                "the backend `{}` has no volumes for galaxies: {why}",
                self.settings.name
            ));
        }
        // C89, C134(7): the Hub's directories apart from the kind's, as
        // the host resolves them now.
        let trees = &self.host.trees;
        let socket_dir = socket_dir(&self.settings.podman.socket);
        let kind_roots: Vec<&Path> = [trees.data.parent(), trees.run_i.parent(), Some(socket_dir)]
            .into_iter()
            .flatten()
            .collect();
        crate::podman::host::paths_apart(
            &[
                self.settings.layout.data_dir(),
                self.settings.keys_dir.as_path(),
            ],
            &kind_roots,
        )
        .map_err(|why| refusal(Refusal::Refused(why)))?;
        // C134(2): the installation id, made once by the serving Hub.
        let hub_label =
            match installation_label(self.settings.layout.data_dir(), !self.settings.observe) {
                Ok(label) => label,
                // No id yet: `check` makes none, and its probes carry the
                // kind's fixed label, which every Hub's housekeeping
                // cleans (C137(5)).
                Err(why) if self.settings.observe => {
                    tracing::info!(backend = %self.name(), "{why}");
                    CHECK_LABEL.to_owned()
                }
                Err(why) => return Err(refusal(Refusal::Refused(why))),
            };
        let kind_version = self.record_key(&checked).await.unwrap_or_else(|| {
            format!(
                "{KIND} {}; setup {}; inputs unread",
                checked.info.version.version, checked.setup_version
            )
        });
        // The peer: a restart since the last look marks every instance.
        self.compare_peer(&checked.client, &hub_label, checked.peer)
            .await;
        // C125(2): every stored id inside the ranges.
        match self.records.container_uids().await {
            Ok(stored) => check_stored_uids(
                &stored,
                self.settings.podman.space_uids,
                self.settings.podman.build_uids,
            )
            .map_err(|why| refusal(Refusal::Refused(why)))?,
            Err(e) if crate::error::Error::of(&e) == Some(crate::error::Error::Unsupported) => {}
            Err(e) => return Err(e),
        }
        let foreign = self
            .find_foreign(&checked.client, &hub_label)
            .await
            .map_err(|e| self.api_error("the runtime user's containers cannot be listed", &e))?;
        let image = self.maint_image(&checked.client).await.map_err(refusal)?;
        let runtime_uid = checked.runtime.0;
        let probe_id = ids::probe_id(
            self.settings.podman.space_uids,
            self.settings.podman.build_uids,
        )
        .ok_or_else(|| {
            refusal(Refusal::Refused(
                "space_uids and build_uids leave no id from 1000 below 65534 for the probes".into(),
            ))
        })?;
        // The probes shaped as a build run as an id no build holds
        // (C138(7)), held until establishment ends; the ids builds before
        // a restart left are reserved first, and a listing that fails
        // leaves the establishment undecided (not seen is not gone).
        self.reserve_left(&checked.client)
            .await
            .map_err(|e| refusal(Refusal::Unavailable(e.message)))?;
        let build_loan = self.builds.lend_uid(self.settings.podman.build_uids);
        let manager_cgroup =
            (self.host.show)(format!("user@{runtime_uid}.service"), "ControlGroup")
                .await
                .ok()
                .filter(|c| c.starts_with('/'));
        let addresses = (self.host.addresses)();
        let probing = Probing {
            client: &checked.client,
            info: &checked.info,
            image: &image,
            hub_label: &hub_label,
            trees: &self.host.trees,
            runtime_uid,
            hub_uid: self.host.hub.0,
            probe_id,
            build_id: build_loan.as_ref().map(|l| l.uid),
            setup: true,
            addresses,
            listen: self.host.listen.clone(),
            hidden: vec![
                self.settings.layout.data_dir().to_path_buf(),
                self.settings.podman.socket.clone(),
            ],
            route: self.host.route.clone(),
            without_ipv6: crate::podman::host::without_ipv6(&self.host.if_inet6),
            maker: &self.maker,
            book: &self.probes,
            cgroup_root: self.host.cgroup_root.clone(),
            manager_cgroup: manager_cgroup.clone(),
        };
        let undecided = |u: Undecided| match u {
            Undecided::Unavailable(why) => refusal(Refusal::Unavailable(why)),
            Undecided::Refused(why) => refusal(Refusal::Refused(why)),
            Undecided::Failed(why) => Error::new(
                ErrorCode::BackendRuntimeRefused,
                format!(
                    "the backend `{}` could not establish its protections: {why}",
                    self.name()
                ),
            ),
        };
        let adopted = lock(&self.state).adopted.take().filter(|last| {
            last.kind_version == kind_version && last.hub_version == openseat_types::VERSION
        });
        // The record taken: no probe container is started (C83, C134(7)).
        let service = if adopted.is_some() {
            establish::service_limits_unstarted(&probing).await
        } else {
            establish::service_limits(&probing).await
        }
        .map_err(undecided)?;
        let (protections, attempts, allow_refused, sources) = match adopted {
            Some(last) => {
                // With the record, the sources are tested on a running
                // container of this Hub's, or at the next start.
                let sources = self
                    .sources_from_running(
                        &checked.client,
                        &hub_label,
                        runtime_uid,
                        manager_cgroup.as_deref(),
                        false,
                    )
                    .await?;
                (last.capabilities.protections, None, None, sources)
            }
            None => {
                let found = establish::establish(&probing, service)
                    .await
                    .map_err(undecided)?;
                let (sources, why) = probing
                    .live(service, |found| {
                        self.sources_on(found, runtime_uid, manager_cgroup.as_deref())
                    })
                    .await
                    .map_err(undecided)?;
                if sources.none() {
                    return Err(refusal(Refusal::Refused(lifetime::unseen_text(
                        &sources, &why,
                    ))));
                }
                (
                    found.reports,
                    Some(found.attempts),
                    found.allow_refused,
                    Some(sources),
                )
            }
        };
        let runtime = Runtime {
            info: checked.info.clone(),
            service,
            setup: true,
        };
        let before = lock(&self.live).clone();
        // One maintenance object for the process (C134(4)): a
        // re-establishment renews it.
        let maint = match &before {
            Some(old) => old
                .maint
                .renewed(checked.client.clone(), runtime, image)
                .map_err(|e| io_error("cannot keep the maintenance's transfer directory", &e))?,
            None => {
                let transfer = Transfer::open(&self.host.trees, runtime_uid).map_err(|e| {
                    refusal(Refusal::Refused(format!(
                        "{}: {e}",
                        self.host.trees.transfer.display()
                    )))
                })?;
                Maint::new(
                    checked.client.clone(),
                    runtime,
                    image,
                    hub_label.clone(),
                    MaintLimits::default(),
                    transfer,
                    self.host.trees.run_i.clone(),
                )
            }
        };
        // `check` starts no maintenance and removes nothing (C134(4)).
        if !self.settings.observe {
            let started = trees::start(&maint)
                .await
                .map_err(|e| self.maint_error("the kind's start", e))?;
            if !started.containers.kept.is_empty() || started.categories.is_some() {
                tracing::warn!(backend = %self.name(), "at the kind's start: {started:?}");
            }
        }
        let live = Arc::new(Live {
            client: checked.client.clone(),
            info: checked.info.clone(),
            runtime: checked.runtime,
            maint: Arc::new(maint),
            service,
            setup: true,
            hub_label,
            manager_cgroup,
            probe_id,
        });
        {
            let mut state = lock(&self.state);
            state.protections = protections;
            state.attempts = attempts;
            state.kind_version = kind_version;
            state.warnings = checked.warnings.clone();
            state.allow_refused = allow_refused;
            state.refused = None;
            state.peer_changed = None;
            // A refusal of the runtime ends only by a container that a
            // source sees (C149): an establishment that found nothing
            // running to test leaves it, and its test, as they are.
            // A start that tests the sources now goes on as the test.
            if sources.is_some() || !state.sources.is_some_and(|s| s.none()) {
                state.sources = sources;
                if state.test != TestStart::Taken {
                    state.test = TestStart::Closed;
                }
            }
            state.foreign = foreign;
        }
        *lock(&self.live) = Some(live);
        if !self.settings.observe {
            self.watch_logs();
        }
        Ok(Backend::capabilities(self))
    }

    /// With the record taken: the sources tested on a running instance of
    /// this Hub's (C134(1)); `None` when none runs (then the next start
    /// tests them). One that no source sees refuses the establishment.
    ///
    /// With `retry`, for a refusal that is tried again (C149(1)): a
    /// running run of this Hub's is tested like an instance, and the
    /// verdict counts only if the container still runs after the test
    /// (C146(3)).
    async fn sources_from_running(
        &self,
        client: &Client,
        hub_label: &str,
        runtime_uid: u32,
        manager: Option<&str>,
        retry: bool,
    ) -> Result<Option<lifetime::Sources>> {
        let listed = client
            .list(HUB_LABEL, hub_label)
            .await
            .map_err(|e| self.api_error("the instances cannot be listed", &e))?;
        for c in listed.iter().filter(|c| {
            let role = c.labels.get(ROLE_LABEL).map(String::as_str);
            (role == Some("instance") || (retry && role == Some("run")))
                && c.state.as_deref() == Some("running")
        }) {
            let Ok(found) = client.inspect(&c.id).await else {
                continue;
            };
            if found.state.running != Some(true) {
                continue;
            }
            let (sources, why) = self.sources_on(&found, runtime_uid, manager);
            if retry && !matches!(client.inspect(&c.id).await, Ok(again) if runs_now(&again)) {
                continue;
            }
            if sources.none() {
                return Err(Refusal::Refused(lifetime::unseen_text(&sources, &why))
                    .to_error(&self.settings.name));
            }
            return Ok(Some(sources));
        }
        Ok(None)
    }

    /// Tries again the sources of liveness while none sees (C148(2),
    /// C149(1)), and nothing else: no probe, no maintenance, nothing that
    /// runs is touched. On a running instance or run of this Hub's, the
    /// sources are tested: one that a source sees ends the refusal, one
    /// that none sees leaves it and is the error. With nothing running,
    /// the refusal stands, and one start is let through as the test
    /// ([`Self::refusal_gate`]); every other start stays refused. While a
    /// test start is under way, it decides, and nothing is done here. A
    /// look that fails leaves the refusal.
    async fn retry_sources(&self) -> Result<()> {
        {
            let state = lock(&self.state);
            if !state.sources.is_some_and(|s| s.none()) || state.test == TestStart::Taken {
                return Ok(());
            }
        }
        let live = self.live()?;
        let found = self
            .sources_from_running(
                &live.client,
                &live.hub_label,
                live.runtime.0,
                live.manager_cgroup.as_deref(),
                true,
            )
            .await?;
        let mut state = lock(&self.state);
        // Only a refusal that still stands is changed.
        if !state.sources.is_some_and(|s| s.none()) {
            return Ok(());
        }
        match found {
            Some(sources) => {
                state.sources = Some(sources);
                state.test = TestStart::Closed;
            }
            None if state.test == TestStart::Closed => state.test = TestStart::Offered,
            None => {}
        }
        Ok(())
    }

    /// What a start is under, decided before it makes anything (C149(1)):
    /// `None` while the kind does not refuse its runtime; the guard of
    /// the test for the one start that is let through while it does; the
    /// refusal, marked as one that left nothing started, for every other
    /// start meanwhile.
    fn refusal_gate(&self) -> Result<Option<TestGuard<'_>>> {
        let mut state = lock(&self.state);
        if !state.sources.is_some_and(|s| s.none()) {
            return Ok(None);
        }
        if state.test == TestStart::Offered {
            state.test = TestStart::Taken;
            return Ok(Some(self.test_guard()));
        }
        Err(crate::error::mark_runtime_refused(Error::new(
            ErrorCode::BackendRuntimeRefused,
            SOURCES_NONE,
        )))
    }

    fn test_guard(&self) -> TestGuard<'_> {
        TestGuard {
            state: &self.state,
            done: &self.test_done,
            ran: std::sync::atomic::AtomicBool::new(false),
            decided: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The gate a start passes just before its container is started
    /// (C150(3), C151(1), C151(2)). What comes before, the directories,
    /// the image and the working copy, is made beside other starts.
    ///
    /// `held` is the guard of a start that is the test of a refusal
    /// already ([`Self::refusal_gate`]): it goes through. Once a source
    /// of liveness has seen a container, every start does. While the
    /// sources are untried, one start at a time goes through and tests
    /// them on its container, and the others wait here, for the time
    /// from that container's start to the verdict on it, and at most
    /// [`Host::gate_wait`]. They go on by what the first found: like any
    /// other start when it was seen, and one of them as the next test
    /// when it decided nothing. When it was not seen, or the wait ran
    /// out, the start is refused, marked as one that left nothing
    /// started: its container was made and never started, and the caller
    /// deletes it. A start beside the first is so never stopped because
    /// the first was not seen, and never waits long enough to meet a
    /// time limit of its own.
    async fn test_turn<'a>(&'a self, held: Option<TestGuard<'a>>) -> Result<Option<TestGuard<'a>>> {
        if held.is_some() {
            return Ok(held);
        }
        let until = tokio::time::Instant::now() + self.host.gate_wait;
        loop {
            // Asked for before the state is read, so that a test that
            // ends in between is not missed.
            let done = self.test_done.notified();
            tokio::pin!(done);
            done.as_mut().enable();
            {
                let mut state = lock(&self.state);
                match state.sources {
                    Some(sources) if !sources.none() => return Ok(None),
                    Some(_) => {
                        return Err(crate::error::mark_runtime_refused(Error::new(
                            ErrorCode::BackendRuntimeRefused,
                            SOURCES_NONE,
                        )));
                    }
                    None if state.test != TestStart::Taken => {
                        state.test = TestStart::Taken;
                        return Ok(Some(self.test_guard()));
                    }
                    None => {}
                }
            }
            if tokio::time::timeout_at(until, done).await.is_err() {
                return Err(crate::error::mark_waited_at_gate(Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    format!(
                        "the Hub is still finding out, on another container it started, \
                         whether it sees the runtime user's containers; this start waited {} \
                         seconds for that and was not made: nothing was started, and it can \
                         be asked for again",
                        self.host.gate_wait.as_secs()
                    ),
                )));
            }
        }
    }

    /// The log watcher (C96), started once.
    fn watch_logs(&self) {
        let mut watcher = lock(&self.watcher);
        if watcher.is_some() {
            return;
        }
        let logs = self.host.trees.logs.clone();
        *watcher = Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(LOG_WATCH).await;
                let logs = logs.clone();
                let _ = tokio::task::spawn_blocking(move || rotate_logs(&logs)).await;
            }
        }));
    }

    /// Removes what start made for an instance that did not start: its
    /// container, environment file, runtime directory and bundle copy.
    async fn undo_start(&self, live: &Live, spec: &InstanceSpec, made: Option<&str>) {
        if let Some(id) = made {
            let _ = live.client.delete(id).await;
        }
        let run = self.host.trees.run_i.join(spec.instance_id.as_str());
        let _ = maint::blocking(move || rundir::remove_env(&run)).await;
        self.remove_run_dir(live, spec.instance_id.as_str()).await;
        let _ = live
            .maint
            .run_ok(
                &MaintOp::Remove {
                    name: spec.instance_id.to_string(),
                },
                &Tree::Bundles(spec.space_id),
                None,
                trees::SHORT_LIMIT,
            )
            .await;
    }

    /// Whether a start failed with `failed` because the environment at
    /// `path` is not there. The Hub cannot look into the runtime's trees,
    /// so maintenance looks, and only after a start failed: Podman makes no
    /// container whose mount has no source, so nothing of the application
    /// ran. An answer other than "nothing is there" is not "missing".
    pub(super) async fn lost_environment(&self, path: &Path, failed: &Error) -> bool {
        if crate::error::refused_before_start(failed) {
            return false;
        }
        let (Some(key), Ok(live)) = (env_key(path), self.live()) else {
            return false;
        };
        let look = live
            .maint
            .run(
                &MaintOp::HasDir {
                    name: key.clone(),
                    uid: RUNTIME_ID,
                    gid: RUNTIME_ID,
                    mode: 0o555,
                },
                &Tree::Category(crate::podman::spec::Category::Envs),
                None,
                trees::SHORT_LIMIT,
            )
            .await;
        let missing = look.is_ok_and(|ended| ended.status == Some(maint::status::NOTHING));
        if missing {
            tracing::warn!(
                backend = %self.name(),
                environment = %key,
                "a start failed because its environment is not on disk: {}",
                failed.message
            );
        }
        missing
    }

    /// Removes a runtime directory; one the workload closed to the Hub is
    /// emptied by maintenance first.
    async fn remove_run_dir(&self, live: &Live, id: &str) {
        let remove = |run_i: PathBuf, id: String| async move {
            maint::blocking(move || rundir::remove(&run_i, &id).is_ok())
                .await
                .unwrap_or(false)
        };
        let run_i = self.host.trees.run_i.clone();
        if !remove(run_i.clone(), id.to_owned()).await
            && trees::empty_run_dir(&live.maint, id).await.is_ok()
        {
            remove(run_i, id.to_owned()).await;
        }
    }

    /// Whether the space may start now: its removal has not begun
    /// (C134(3)), and no container of another installation names it
    /// (C134(2)).
    async fn may_start(&self, live: &Live, space: SpaceId) -> Result<()> {
        self.not_removing(space)?;
        let listed = live
            .client
            .list(SPACE_LABEL, &space.to_string())
            .await
            .map_err(|e| self.api_error("the space's containers cannot be listed", &e))?;
        let foreign: Vec<String> = listed
            .iter()
            .filter(|c| c.labels.get(HUB_LABEL) != Some(&live.hub_label))
            .map(shown_name)
            .collect();
        if !foreign.is_empty() {
            return Err(Error::new(
                ErrorCode::BackendRuntimeRefused,
                format!(
                    "the space has containers of another installation of the Hub ({}): nothing \
                     of it starts here until they are gone; `openseat admin status` names them",
                    foreign.join(", ")
                ),
            ));
        }
        Ok(())
    }

    /// An id is used once (A2 of the sixth run on a real Podman): a start
    /// whose id names a container or a runtime directory is refused before
    /// it makes anything, so that its clean-up never touches what is the
    /// other's. What cannot be looked at counts as in use.
    async fn id_unused(&self, live: &Live, spec: &InstanceSpec) -> Result<()> {
        let name = container_name(&spec.instance_id);
        match live.client.inspect(&name).await {
            Err(ApiError::Status { code: 404, .. }) => {}
            Ok(_) => return Err(id_in_use(&spec.instance_id)),
            Err(e) => return Err(self.api_error("the instance's id cannot be looked up", &e)),
        }
        let run = self.host.trees.run_i.join(spec.instance_id.as_str());
        match std::fs::symlink_metadata(&run) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Ok(_) => Err(id_in_use(&spec.instance_id)),
            Err(e) => Err(self.owner_io_error("the instance's runtime directory", &e)),
        }
    }

    fn not_removing(&self, space: SpaceId) -> Result<()> {
        if lock(&self.lifetimes).removing.contains_key(&space) {
            return Err(Error::new(
                ErrorCode::BackendRuntimeRefused,
                "the space is being removed: nothing of it starts",
            ));
        }
        Ok(())
    }

    async fn start_inner(&self, live: &Live, spec: &InstanceSpec) -> Result<InstanceRef> {
        // Taken at once, so that a start that fails on the way leaves none.
        let first_deadline = self
            .first_deadlines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&spec.instance_id.to_string());
        let instance = InstanceRef::new(spec.instance_id.clone());
        // Made before anything, so no crash of the application
        // (C148(1)); one start is the test of the refusal (C149(1)).
        let mut test = self.refusal_gate()?;
        self.may_start(live, spec.space_id).await?;
        self.id_unused(live, spec).await?;
        let (volumes, _held) = self.start_volumes(live, &spec.volumes).await?;
        if spec.command.is_empty() {
            return Err(Error::new(
                ErrorCode::InstanceExitedAtStart,
                "the launch command is empty; the content type or the space's `[launch]` must \
                 give one",
            ));
        }
        let Some(image) = spec.image.clone() else {
            return Err(crate::error::unsupported_here(
                "an instance on a `podman` backend runs in an image, and the deployment named \
                 none",
            ));
        };
        // C92: an allowed network only where the rules deny what it must
        // not reach.
        if spec.network == Network::Allow {
            if let Some(why) = lock(&self.state).allow_refused.clone() {
                return Err(Error::new(ErrorCode::BackendRuntimeRefused, why));
            }
            let addresses = (self.host.addresses)().map_err(|why| {
                Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    format!("the host's addresses cannot be read: {why}"),
                )
            })?;
            netrules::check_before_allowed_start(&self.host.show, live.runtime.0, &addresses)
                .await
                .map_err(|why| {
                    Error::new(
                        ErrorCode::BackendRuntimeRefused,
                        format!("an instance with an allowed network is not started: {why}"),
                    )
                })?;
        }
        // Whether a keep tag was removed after the look (C148(3)).
        let seen = self.keep_seen();
        let found_image = live
            .client
            .image_inspect(&image)
            .await
            .map_err(|e| match e {
                ApiError::Status { code: 404, .. } => self.image_gone(&image),
                e => self.api_error("cannot inspect the instance's image", &e),
            })?;
        self.image_here(&found_image.id);
        api::check_image(&found_image).map_err(|e| self.api_error("the instance's image", &e))?;
        // Kept from now on, whatever the hourly pass last saw (C141(1)).
        // Held until what is started exists (C148(3)).
        let _kept = self.keep_now(live, &found_image, seen).await?;
        let (uid, host) = self.space_ids(live, spec.space_id).await?;
        trees::prepare_space(&live.maint, spec.space_id, uid)
            .await
            .map_err(|e| self.maint_error("the space's data directory", e))?;
        // Its own copy of the bundle, the runtime user's and read-only.
        trees::prepare_bundles(&live.maint, spec.space_id)
            .await
            .map_err(|e| self.maint_error("the space's bundles", e))?;
        let id = spec.instance_id.to_string();
        live.maint
            .run_ok(
                &MaintOp::Mkdir {
                    name: id.clone(),
                    uid: RUNTIME_ID,
                    gid: RUNTIME_ID,
                    mode: 0o755,
                },
                &Tree::Bundles(spec.space_id),
                None,
                trees::SHORT_LIMIT,
            )
            .await
            .map_err(|e| self.maint_error("the instance's bundle", e))?;
        if let Err(e) = live
            .maint
            .cross_in(
                &spec.bundle_path,
                &Tree::Bundle(spec.space_id, id.clone()),
                (RUNTIME_ID, RUNTIME_ID),
                self.settings.bundle_limits,
                BUNDLE_LIMIT,
            )
            .await
        {
            self.undo_start(live, spec, None).await;
            return Err(self.maint_error("the instance's bundle", e));
        }
        // The runtime directory, the environment file and the log.
        let pairs = self.pairs(spec);
        let env: BTreeMap<String, String> = spec
            .env
            .iter()
            .map(|(k, v)| (k.clone(), translate(&pairs, v)))
            .collect();
        let name = container_name(&spec.instance_id);
        let log = self.host.trees.logs.join(log_name(&name));
        let link = logs::instance_log(&self.settings.layout, &spec.instance_id);
        let (run_i, runtime_uid, hub_uid) = (
            self.host.trees.run_i.clone(),
            live.runtime.0,
            self.host.hub.0,
        );
        let id_made = id.clone();
        // The file work off the runtime's threads (C120(3)).
        let made = maint::blocking(move || -> std::io::Result<()> {
            let dir = rundir::make_run_dir(&run_i, &id_made, runtime_uid, host, hub_uid)?;
            rundir::write_env(dir.as_fd(), &env, host)?;
            establish::make_log(&log)?;
            if let Some(parent) = link.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&log, &link)?;
            Ok(())
        })
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
        if let Err(e) = made {
            self.undo_start(live, spec, None).await;
            return Err(self.owner_io_error("cannot make the instance's runtime directory", &e));
        }
        // The Hub's socket, bound by the Hub before the start: given to
        // the space alone (C91, C134(7)), adoption included.
        let socket_dir = self.host.trees.run_h.join(&id);
        let given = {
            let socket_dir = socket_dir.clone();
            maint::blocking(move || -> std::io::Result<bool> {
                if !socket_dir.is_dir() {
                    return Ok(false);
                }
                if socket_dir.join(HUB_SOCKET_NAME).exists() {
                    rundir::open_socket_to(&socket_dir, HUB_SOCKET_NAME, host)?;
                }
                // This container's shim reads the deadline file (C153(1)).
                std::fs::write(socket_dir.join(runs::DEADLINE_NOTE), b"")?;
                // The first deadline is there before the container is: an
                // instance of a space on one node never runs without one.
                if let Some(deadline) = first_deadline {
                    runs::write_moving_deadline(&socket_dir, deadline)?;
                }
                Ok(true)
            })
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
        };
        let has_socket_dir = match given {
            Ok(has) => has,
            Err(e) => {
                self.undo_start(live, spec, None).await;
                return Err(self.owner_io_error("cannot give the Hub socket to the space", &e));
            }
        };
        let image_env = image_env(&found_image.config.env);
        let mut plan = self.instance_plan(
            spec,
            &live.hub_label,
            &found_image.id,
            image_env,
            uid,
            has_socket_dir,
        );
        volumes::add_to_plan(&mut plan, volumes);
        let there = self.volumes_still_there(&spec.volumes).await;
        if let Err(e) = there.and_then(|()| self.not_removing(spec.space_id)) {
            self.undo_start(live, spec, None).await;
            return Err(e);
        }
        let created = match live.client.create(&plan).await {
            Ok(created) => created,
            Err(e) => {
                let left = matches!(e, ApiError::LeftOver { .. }).then_some(plan.name.as_str());
                self.undo_start(live, spec, left).await;
                return Err(self
                    .create_error(
                        &live.client,
                        "the instance's container was not made",
                        &plan,
                        &e,
                    )
                    .await);
            }
        };
        let mut refused_after = false;
        let compared = async {
            live.client
                .init(&created.id)
                .await
                .map_err(|e| self.api_error("the instance's container was not initialised", &e))?;
            let found =
                live.client.inspect(&created.id).await.map_err(|e| {
                    self.api_error("the instance's container cannot be inspected", &e)
                })?;
            let differences =
                drift::differences(&found, &live.info, &plan, &live.service, live.setup);
            if !differences.is_empty() {
                // The values found are for the log; the owner is told what
                // differs (F16 of the review of 4.3-F).
                let shown: Vec<String> = differences.iter().map(ToString::to_string).collect();
                tracing::warn!(
                    backend = %self.name(),
                    instance = %spec.instance_id,
                    "the runtime made the instance's container other than asked: {}",
                    shown.join("; ")
                );
                let mut what: Vec<&str> = differences.iter().map(|d| d.what).collect();
                what.dedup();
                return Err(Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    format!(
                        "the runtime made the instance's container other than asked, and it was \
                         deleted before it started: {} differ (the Hub's log has the values)",
                        what.join(", ")
                    ),
                ));
            }
            self.not_removing(spec.space_id)?;
            // While the sources are untried, one container at a time is
            // started and tested (C150(3), C151(1)).
            test = self.test_turn(test.take()).await?;
            // The wait may have been long: asked again (C152).
            self.not_removing(spec.space_id)?;
            live.client
                .start(&created.id)
                .await
                .map_err(|e| self.api_error("the instance's container was not started", &e))?;
            if let Some(test) = &test {
                test.ran();
            }
            match self
                .after_start(live, &plan.name, &created.id, test.as_ref())
                .await?
            {
                None => Ok(()),
                Some(refusal) => {
                    refused_after = true;
                    Err(refusal)
                }
            }
        }
        .await;
        if let Err(e) = compared {
            if refused_after {
                // The container ran under a refused runtime: it is
                // stopped and removed, and the start then counts as not
                // made, so it is no crash of the application (C149(1),
                // C149(3)). One that cannot be removed is answered
                // without the mark.
                let gone = matches!(
                    live.client.delete(&created.id).await,
                    Ok(()) | Err(ApiError::Status { code: 404, .. })
                );
                self.undo_start(live, spec, (!gone).then_some(created.id.as_str()))
                    .await;
                if !gone {
                    return Err(e);
                }
                let mut removed = crate::error::mark_runtime_refused(e);
                removed.message = format!(
                    "{}; the instance's container had started, and was stopped and removed",
                    removed.message
                );
                return Err(removed);
            }
            self.undo_start(live, spec, Some(&created.id)).await;
            return Err(e);
        }
        lock(&self.lifetimes)
            .owners
            .insert(spec.instance_id.clone(), host);
        Ok(instance)
    }

    /// An I/O error as the space's owner is told it: what failed and the
    /// kernel's word, without the Hub's paths (F16 of the review of
    /// 4.3-F); the whole error is in the Hub's log.
    fn owner_io_error(&self, what: &str, e: &std::io::Error) -> Error {
        tracing::warn!(backend = %self.name(), "{what}: {e}");
        let word = match e.raw_os_error() {
            Some(n) => std::io::Error::from_raw_os_error(n).to_string(),
            None => e.kind().to_string(),
        };
        let code = if e.kind() == std::io::ErrorKind::StorageFull {
            ErrorCode::StorageNoSpace
        } else {
            ErrorCode::InstanceLost
        };
        Error::new(code, format!("{what}: {word}"))
    }

    /// Notes the cgroup Podman reports for a container, when it lies below
    /// the user manager's, and whether its scope is read there now
    /// (C134(1)); while it runs, the kills for memory the Hub reads in it.
    fn note_cgroup(&self, live: &Live, name: &str, found: &ContainerInspect) {
        let Some(path) = found.state.cgroup_path.as_deref().filter(|p| !p.is_empty()) else {
            return;
        };
        let Some(manager) = live.manager_cgroup.as_deref() else {
            return;
        };
        if !lifetime::cgroup_below(path, manager) {
            return;
        }
        let root = &self.host.cgroup_root;
        let seen = lifetime::scope_state(root, path, false) == lifetime::Scope::Populated;
        let kills = lifetime::oom_kills(root, path);
        let mut lifetimes = lock(&self.lifetimes);
        let entry = lifetimes
            .cgroups
            .entry(name.to_owned())
            .or_insert_with(|| (path.to_owned(), false));
        if entry.0 == path {
            entry.1 |= seen;
        } else if seen {
            *entry = (path.to_owned(), true);
        }
        if let Some(kills) = kills {
            let seen = lifetimes.oom.entry(name.to_owned()).or_insert(0);
            *seen = (*seen).max(kills);
        }
    }

    /// After a start: the container's cgroup noted, and, when no source of
    /// liveness was tested yet (the record was taken and nothing ran),
    /// the sources tested on it (C134(1)): with none the start fails and
    /// the backend starts nothing more.
    ///
    /// The sources are tested only on a container that Podman reports
    /// running, and the verdict is kept only when Podman still reports it
    /// running after the test. A container that ended before or during the
    /// test (a run that exits at once) proves nothing either way: Podman
    /// names no conmon pid and no cgroup for it, and its conmon may be gone
    /// from `/proc`. The sources then stay untested, and the next start
    /// tests them. A running container whose conmon pid or cgroup Podman
    /// does not name yet is asked again, within [`PROOFS_WAIT`]; past it,
    /// the sources are tested on what it shows, and refuse as before.
    ///
    /// `Ok(Some(refusal))` when the test refused the runtime: the
    /// container was started and still runs, and the caller stops it
    /// (C146(4)). What the test cannot decide, a container Podman cannot
    /// be asked about while it is tested, is never a refusal: the sources
    /// stay untested, and the next start tests them.
    ///
    /// A start that finds the verdict "none" stored, by a start that
    /// tested while this one was made, is under the refusal too (C149(3)):
    /// its container, if it still runs, is refused like the one tested.
    /// Since C150(3) that is only a start that was past the gate when
    /// the sources were tried anew: while they are untried, one start at
    /// a time is let through, and it holds `test`.
    /// `test` is held by the one start let through as the test: of a
    /// refusal that stands (C149(1)), or of the untried sources
    /// (C150(3)). The sources are tested on its container whatever is
    /// stored; one that a source sees ends the refusal, one that none
    /// sees leaves it or begins it, and a test that decides nothing
    /// leaves the test to a later start ([`TestGuard`]).
    async fn after_start(
        &self,
        live: &Live,
        name: &str,
        id: &str,
        test: Option<&TestGuard<'_>>,
    ) -> Result<Option<Error>> {
        let mut found = match live.client.inspect(id).await {
            Ok(found) => found,
            Err(e) => return Err(self.api_error("the started container cannot be inspected", &e)),
        };
        self.note_cgroup(live, name, &found);
        if test.is_none() {
            match lock(&self.state).sources {
                None => {}
                Some(stored) if stored.none() && runs_now(&found) => {
                    return Ok(Some(Error::new(
                        ErrorCode::BackendRuntimeRefused,
                        format!("{SOURCES_NONE}. Another start found this while this one was made"),
                    )));
                }
                Some(_) => return Ok(None),
            }
        }
        let undecided = |e: &ApiError| -> Result<Option<Error>> {
            tracing::warn!(
                backend = %self.name(),
                container = name,
                "the started container could not be inspected while the sources of liveness \
                 were tested ({e}); nothing is decided, and the next start tests them"
            );
            Ok(None)
        };
        let deadline = tokio::time::Instant::now() + self.host.proofs_wait;
        loop {
            if !runs_now(&found) {
                tracing::info!(
                    backend = %self.name(),
                    container = name,
                    "the sources of liveness are not tested on a container that no longer \
                     runs; the next start tests them"
                );
                return Ok(None);
            }
            if has_proofs(&found) || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(PROOFS_STEP).await;
            found = match live.client.inspect(id).await {
                Ok(found) => found,
                Err(e) => return undecided(&e),
            };
        }
        let (sources, why) =
            self.sources_on(&found, live.runtime.0, live.manager_cgroup.as_deref());
        // What the test read is a proof only of a container that still ran
        // when it was read.
        match live.client.inspect(id).await {
            Ok(again) if runs_now(&again) => {}
            Ok(_) => {
                tracing::info!(
                    backend = %self.name(),
                    container = name,
                    "the container ended while the sources of liveness were tested; the next \
                     start tests them"
                );
                return Ok(None);
            }
            Err(e) => return undecided(&e),
        }
        // A verdict a concurrent start stored first stands: it is not
        // replaced by this one (C147(5)).
        let kept = {
            let mut state = lock(&self.state);
            if test.is_some() {
                // The test's verdict: it replaces only a refusal, which
                // one that sees ends and one that does not leaves.
                if let Some(test) = test {
                    test.decided();
                }
                state.test = TestStart::Closed;
                if state.sources.is_none_or(|s| s.none()) {
                    state.sources = Some(sources);
                }
            }
            *state.sources.get_or_insert(sources)
        };
        if test.is_some() && !kept.none() {
            tracing::info!(
                backend = %self.name(),
                container = name,
                "a source of liveness sees the container started as the test: the backend no \
                 longer refuses its runtime"
            );
        }
        if kept != sources {
            tracing::info!(
                backend = %self.name(),
                container = name,
                "the sources of liveness were tested by another start meanwhile; its verdict \
                 stands"
            );
        }
        if kept.none() {
            return Ok(Some(
                Refusal::Refused(lifetime::unseen_text(&kept, &why)).to_error(&self.settings.name),
            ));
        }
        Ok(None)
    }

    /// The status of an instance whose container `found` is, by C97 and
    /// C134(1): loss only from the sources that saw a live container.
    async fn judge(
        &self,
        live: &Live,
        instance: &InstanceRef,
        found: &ContainerInspect,
    ) -> Result<Status> {
        let name = container_name(&instance.instance_id);
        let state = &found.state;
        match state.status.as_deref() {
            Some("exited" | "stopped") => return Ok(self.ended(live, instance, found).await),
            Some("created" | "configured" | "initialized") => return Ok(Status::Starting),
            _ => {}
        }
        if state.running != Some(true) {
            // A passing state (stopping, paused, removing): this one entry
            // is not decided (C134(7)).
            return Err(crate::error::busy(
                "instance",
                format!(
                    "Podman reports the instance's container in the state {:?}: nothing is \
                     decided until it says more",
                    state.status
                ),
            ));
        }
        self.note_cgroup(live, &name, found);
        let sources = lock(&self.state).sources.unwrap_or_default();
        let marked = lock(&self.lifetimes).replace.contains(&name);
        let first = lock(&self.lifetimes).conmon.get(&name).copied();
        let (conmon, seen) = match state.conmon_pid {
            Some(pid) => lifetime::conmon(
                &self.host.proc_root,
                &self.host.signal,
                sources,
                pid,
                live.runtime.0,
                first,
            ),
            None => (Conmon::Unknown, None),
        };
        if let Some(start) = seen {
            lock(&self.lifetimes)
                .conmon
                .entry(name.clone())
                .or_insert(start);
        }
        // A restart of the manager makes the kind look again; only a
        // monitor seen gone is deleted with force, one whose state is
        // unknown stays busy (C137(2)).
        if marked && conmon == Conmon::Unknown {
            return Err(crate::error::busy(
                "instance",
                format!(
                    "the user manager of instance `{instance}` restarted and the state of its \
                     conmon cannot be told: nothing is decided until it can"
                ),
            ));
        }
        if marked && conmon == Conmon::Alive {
            lock(&self.lifetimes).replace.remove(&name);
        }
        if conmon == Conmon::Gone {
            if !sources.cgroup {
                // Its scope cannot be read: deleting it would leave a loss
                // that is never decided, and a writer that may live.
                return Err(crate::error::busy(
                    "instance",
                    format!(
                        "the conmon of instance `{instance}` is gone, or its user manager \
                         restarted, and the Hub cannot read the container's cgroup: nothing is \
                         decided and nothing is replaced"
                    ),
                ));
            }
            // Noted with its scope before the delete, so that a Hub that
            // restarts meanwhile still decides by the scope (C137(2)).
            let noted = lock(&self.lifetimes).cgroups.get(&name).cloned();
            let Some((path, seen)) = noted else {
                return Err(crate::error::busy(
                    "instance",
                    format!(
                        "the conmon of instance `{instance}` is gone and the Hub has not noted \
                         its container's cgroup: nothing is decided and nothing is replaced"
                    ),
                ));
            };
            // In the Hub's own data directory, where the workload cannot
            // remove it.
            let (data_dir, id) = (
                self.settings.layout.data_dir().to_path_buf(),
                instance.instance_id.to_string(),
            );
            let note = maint::blocking(move || rundir::note_deleted(&data_dir, &id, &path, seen))
                .await
                .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
            if let Err(e) = note {
                return Err(crate::error::busy(
                    "instance",
                    format!(
                        "the conmon of instance `{instance}` is gone and the Hub could not note \
                         its scope before deleting it ({e}): nothing is decided"
                    ),
                ));
            }
            // Deleted with force; lost once its scope is empty.
            match live.client.delete(&found.id).await {
                Ok(()) | Err(ApiError::Status { code: 404, .. }) => {}
                Err(e) => {
                    return Err(self.api_error("the instance's container could not be deleted", &e));
                }
            }
            {
                let mut lifetimes = lock(&self.lifetimes);
                lifetimes.ending.insert(name.clone(), found.id.clone());
                lifetimes.conmon.remove(&name);
            }
            return self.ending(instance, &name);
        }
        let socket = self
            .host
            .trees
            .run_i
            .join(instance.instance_id.as_str())
            .join(SOCKET_NAME);
        Ok(if socket.exists() {
            Status::Running
        } else {
            Status::Starting
        })
    }

    /// An instance whose container was deleted with force: lost once its
    /// scope is empty, unknown until then (C97, C134(1)).
    fn ending(&self, instance: &InstanceRef, name: &str) -> Result<Status> {
        let known = lock(&self.lifetimes).cgroups.get(name).cloned();
        let scope = match &known {
            Some((path, seen)) => lifetime::scope_state(&self.host.cgroup_root, path, *seen),
            None => lifetime::Scope::Unknown,
        };
        if scope == lifetime::Scope::Empty {
            let mut lifetimes = lock(&self.lifetimes);
            lifetimes.ending.remove(name);
            lifetimes.replace.remove(name);
            lifetimes.cgroups.remove(name);
            lifetimes.oom.remove(name);
            return Ok(Status::Exited {
                code: None,
                reason: ExitReason::Lost,
            });
        }
        Err(crate::error::busy(
            "instance",
            format!(
                "the container of instance `{instance}` was deleted with force since its conmon \
                 is gone, and a process of it may still run (its scope is not empty, or cannot \
                 be read): it is counted lost only once its scope is empty"
            ),
        ))
    }

    /// How an exited container ended: Podman's status and its word on a
    /// kill for memory, or a kill for memory the Hub read itself in the
    /// container's scope while it ran (C134(7)); the exit record only as a
    /// claim of the space, kept where it agrees with Podman (a signal whose
    /// number Podman's status carries, a kill for memory with status 137).
    async fn ended(&self, live: &Live, instance: &InstanceRef, found: &ContainerInspect) -> Status {
        let code = found.state.exit_code;
        let name = container_name(&instance.instance_id);
        let claims = match self.owner(live, instance).await {
            Ok(owner) => {
                let dir = self.host.trees.run_i.join(instance.instance_id.as_str());
                std::fs::File::open(&dir)
                    .ok()
                    .and_then(|d| maint::claims(d.as_fd(), rundir::EXIT_FILE, owner))
            }
            Err(_) => None,
        };
        let seen_kills = lock(&self.lifetimes).oom.get(&name).copied().unwrap_or(0);
        let ended = maint::describe_end(code, found.state.oom_killed, claims, false);
        let reason = if ended.oom_killed == Some(true)
            || seen_kills > 0
            || (code == Some(137) && ended.claims.is_some_and(|c| c.oom_kills > 0))
        {
            ExitReason::OomKilled
        } else if let Some(signal) = ended.claims.and_then(|c| c.signal)
            && code == Some(128 + signal)
        {
            ExitReason::Signalled(signal)
        } else {
            ExitReason::Exited
        };
        Status::Exited { code, reason }
    }

    async fn status_inner(&self, live: &Live, instance: &InstanceRef) -> Result<Status> {
        let name = container_name(&instance.instance_id);
        let ending = lock(&self.lifetimes).ending.contains_key(&name);
        if ending {
            return self.ending(instance, &name);
        }
        match live.client.inspect(&name).await {
            Ok(found) => self.judge(live, instance, &found).await,
            Err(ApiError::Status { code: 404, .. }) => {
                let run = self.host.trees.run_i.join(instance.instance_id.as_str());
                // One the kind deleted with force, before a restart of the
                // Hub: still decided by its scope (C137(2)), by the Hub's
                // own note.
                let (data_dir, id) = (
                    self.settings.layout.data_dir().to_path_buf(),
                    instance.instance_id.to_string(),
                );
                let noted = maint::blocking(move || rundir::read_deleted(&data_dir, &id))
                    .await
                    .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
                if matches!(noted, Ok(None)) && std::fs::symlink_metadata(&run).is_err() {
                    return Err(unknown_instance(instance));
                }
                match noted {
                    Ok(None) => Ok(Status::Exited {
                        code: None,
                        // Podman does not know it, and the Hub did not
                        // delete it: gone.
                        reason: ExitReason::Lost,
                    }),
                    Ok(Some((path, seen)))
                        if live
                            .manager_cgroup
                            .as_deref()
                            .is_some_and(|m| lifetime::cgroup_below(&path, m)) =>
                    {
                        lock(&self.lifetimes)
                            .cgroups
                            .insert(name.clone(), (path, seen));
                        lock(&self.lifetimes)
                            .ending
                            .insert(name.clone(), String::new());
                        self.ending(instance, &name)
                    }
                    Ok(Some((path, _))) => Err(crate::error::busy(
                        "instance",
                        format!(
                            "instance `{instance}` was deleted with force by the Hub, and the \
                             scope it noted ({path}) is not below the runtime user's manager: \
                             nothing is decided"
                        ),
                    )),
                    Err(e) => Err(crate::error::busy(
                        "instance",
                        format!(
                            "instance `{instance}` is not known to Podman and the note of its \
                             delete cannot be read ({e}): nothing is decided"
                        ),
                    )),
                }
            }
            // An API that does not answer is never loss (C97).
            Err(e) => Err(self.api_error("the instance's state is not known", &e)),
        }
    }

    /// The metadata of a listed container, from its labels.
    fn metadata(labels: &BTreeMap<String, String>) -> Option<InstanceMetadata> {
        Some(InstanceMetadata {
            instance_id: labels.get(INSTANCE_LABEL)?.parse().ok()?,
            space_id: labels.get(SPACE_LABEL)?.parse().ok()?,
            version_id: labels.get(VERSION_LABEL)?.parse().ok()?,
            spec_hash: labels.get(SPEC_HASH_LABEL)?.clone(),
            started_at: labels.get(STARTED_LABEL)?.parse().ok()?,
            user_id: match labels.get(USER_LABEL) {
                Some(user) => Some(user.parse().ok()?),
                None => None,
            },
        })
    }

    /// Ends a running container as a stop asks: `TERM`, then `KILL` once
    /// `grace` has passed, measured from `asked`, the stop request; never
    /// before (A1 of the sixth run on a real Podman). The kind keeps the
    /// time itself: Podman's own stop takes whole seconds and is not
    /// trusted to keep a grace shorter than one.
    async fn end_within(
        &self,
        live: &Live,
        name: &str,
        grace: Duration,
        asked: tokio::time::Instant,
    ) -> Result<()> {
        let grace = grace.min(api::MAX_STOP_GRACE);
        match live.client.kill(name, 15).await {
            Ok(()) => {}
            // Gone, or not running: nothing to end.
            Err(ApiError::Status {
                code: 404 | 409, ..
            }) => return Ok(()),
            Err(e) => return Err(self.api_error("the instance was not asked to stop", &e)),
        }
        let left = grace.saturating_sub(asked.elapsed());
        if !left.is_zero() {
            match live.client.wait(name, left).await {
                Ok(_) | Err(ApiError::Status { code: 404, .. }) => return Ok(()),
                // Not ended within the grace, or no word on it: the force
                // waits for the grace all the same.
                Err(_) => tokio::time::sleep_until(asked + grace).await,
            }
        }
        match live.client.kill(name, 9).await {
            Ok(())
            | Err(ApiError::Status {
                code: 404 | 409, ..
            }) => {}
            Err(e) => return Err(self.api_error("the instance was not ended by force", &e)),
        }
        let limit = live.client.time_limit(api::Call::Wait);
        let _ = live.client.wait(name, limit).await;
        Ok(())
    }

    async fn stop_inner(&self, live: &Live, instance: &InstanceRef, grace: Duration) -> Result<()> {
        let asked = tokio::time::Instant::now();
        let name = container_name(&instance.instance_id);
        let (space, running) = match live.client.inspect(&name).await {
            Ok(found) => (
                found
                    .config
                    .labels
                    .get(SPACE_LABEL)
                    .and_then(|s| s.parse::<SpaceId>().ok()),
                !matches!(
                    found.state.status.as_deref(),
                    Some("exited" | "stopped" | "created" | "configured" | "initialized")
                ),
            ),
            Err(ApiError::Status { code: 404, .. }) => (None, false),
            Err(e) => return Err(self.api_error("the instance cannot be looked up", &e)),
        };
        if running {
            self.end_within(live, &name, grace, asked).await?;
        }
        match live.client.delete(&name).await {
            Ok(()) | Err(ApiError::Status { code: 404, .. }) => {}
            Err(e) => return Err(self.api_error("the instance's container was not deleted", &e)),
        }
        {
            let mut lifetimes = lock(&self.lifetimes);
            lifetimes.conmon.remove(&name);
            lifetimes.replace.remove(&name);
            lifetimes.ending.remove(&name);
            lifetimes.owners.remove(&instance.instance_id);
            lifetimes.cgroups.remove(&name);
            lifetimes.oom.remove(&name);
        }
        let id = instance.instance_id.to_string();
        self.remove_run_dir(live, &id).await;
        if let Some(space) = space {
            live.maint
                .run_ok(
                    &MaintOp::Remove { name: id },
                    &Tree::Bundles(space),
                    None,
                    trees::SHORT_LIMIT,
                )
                .await
                .map_err(|e| self.maint_error("the instance's bundle", e))?;
        }
        Backend::remove_hub_socket_dir(self, &instance.instance_id).await
    }

    /// C132(3), C134(3): everything of the space, found by its label and
    /// by the space's host id, then its trees by ownership. From its
    /// first step nothing of the space starts; it answers `Ok` only once a
    /// second look finds no container of the runtime user that names the
    /// space or runs as its id, whatever its installation id, and no
    /// runtime or socket directory that names its host id.
    async fn remove_space_inner(&self, live: &Live, space: SpaceId) -> Result<()> {
        // A start of the space under way ends first.
        let deadline = tokio::time::Instant::now() + REMOVE_SPACE_LIMIT;
        while lock(&self.lifetimes).starting.values().any(|s| *s == space) {
            if tokio::time::Instant::now() >= deadline {
                return Err(crate::error::busy(
                    "space",
                    "a start of the space did not end within the removal's time limit",
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let uid = match self.records.container_uid(space).await {
            Ok(Some(uid)) => uid,
            // No id: nothing of the space was ever made here; still, no
            // container may name it.
            Ok(None) => {
                self.remove_runs_of_space(live, space).await?;
                return self.nothing_names(live, space, None).await;
            }
            Err(e) if e.code == ErrorCode::RequestNotFound => {
                self.remove_runs_of_space(live, space).await?;
                return self.nothing_names(live, space, None).await;
            }
            Err(e) => return Err(e),
        };
        let host = ids::host_id(&live.info.host.id_mappings.uidmap, uid).ok_or_else(|| {
            Error::new(
                ErrorCode::BackendRuntimeRefused,
                format!("the runtime's id mapping does not hold the space's id {uid}"),
            )
        })?;
        // Its containers, by the space's label: this Hub's are deleted; one
        // of another installation is never touched, and the removal fails
        // while it is there (C134(2)).
        let listed = live
            .client
            .list(SPACE_LABEL, &space.to_string())
            .await
            .map_err(|e| self.api_error("the space's containers cannot be listed", &e))?;
        for container in &listed {
            if container.labels.get(HUB_LABEL) != Some(&live.hub_label) {
                continue;
            }
            match live.client.delete(&container.id).await {
                Ok(()) | Err(ApiError::Status { code: 404, .. }) => {}
                Err(e) => {
                    return Err(self.api_error("a container of the space was not deleted", &e));
                }
            }
        }
        // The runtime and socket directories that give the space's host id
        // an entry.
        let (run_i, run_h) = (self.host.trees.run_i.clone(), self.host.trees.run_h.clone());
        let run_dirs = maint::blocking(move || given_to(&run_i, host))
            .await
            .map_err(|e| self.maint_error("the runtime directories", e))?
            .map_err(|e| self.owner_io_error("cannot read the runtime directories", &e))?;
        let run_h2 = run_h.clone();
        let socket_dirs = maint::blocking(move || given_to(&run_h2, host))
            .await
            .map_err(|e| self.maint_error("the Hub socket directories", e))?
            .map_err(|e| self.owner_io_error("cannot read the Hub socket directories", &e))?;
        for dir in socket_dirs {
            let run_h = run_h.clone();
            maint::blocking(move || rundir::remove(&run_h, &dir))
                .await
                .map_err(|e| self.maint_error("a Hub socket directory", e))?
                .map_err(|e| {
                    self.owner_io_error("cannot remove a Hub socket directory of the space", &e)
                })?;
        }
        trees::remove_space_owned(&live.maint, space, uid, &run_dirs, REMOVE_SPACE_LIMIT)
            .await
            .map_err(|e| self.maint_error("the space's trees", e))?;
        for dir in run_dirs {
            let run_i = self.host.trees.run_i.clone();
            maint::blocking(move || rundir::remove(&run_i, &dir))
                .await
                .map_err(|e| self.maint_error("a runtime directory", e))?
                .map_err(|e| {
                    self.owner_io_error("cannot remove a runtime directory of the space", &e)
                })?;
        }
        // Its runs' notes and the Hub's scratch of each (C138(9)).
        self.remove_runs_of_space(live, space).await?;
        self.nothing_names(live, space, Some((uid, host))).await
    }

    /// The second look of a space's removal (C134(3)): no container of the
    /// runtime user names the space (whatever its installation id) or runs
    /// as its id, and no runtime or socket directory gives its host id an
    /// entry.
    async fn nothing_names(
        &self,
        live: &Live,
        space: SpaceId,
        ids: Option<(u32, u32)>,
    ) -> Result<()> {
        let all =
            live.client.list_all().await.map_err(|e| {
                self.api_error("the runtime user's containers cannot be listed", &e)
            })?;
        let wanted = space.to_string();
        let mut left = Vec::new();
        for c in &all {
            if c.labels.get(SPACE_LABEL) == Some(&wanted) {
                left.push(shown_name(c));
                continue;
            }
            // One not of this Hub's may run as the space's id.
            let ours = c.labels.get(HUB_LABEL) == Some(&live.hub_label);
            if let (false, Some((uid, _))) = (ours, ids) {
                match live.client.inspect(&c.id).await {
                    Ok(found) if runs_as(&found, uid) => left.push(shown_name(c)),
                    Ok(_) | Err(ApiError::Status { code: 404, .. }) => {}
                    Err(e) => {
                        return Err(self.api_error("a container cannot be inspected", &e));
                    }
                }
            }
        }
        if !left.is_empty() {
            return Err(Error::new(
                ErrorCode::BackendRuntimeRefused,
                format!(
                    "the space is not removed: containers of the runtime user still name it or \
                     run as its id ({}); one of another installation of the Hub is never \
                     touched, and `openseat admin status` names it",
                    left.join(", ")
                ),
            ));
        }
        // Runs of the space the Hub still has a note of (C138(9)).
        let runs = self.runs_of_space(space).await?;
        if !runs.is_empty() {
            return Err(Error::new(
                ErrorCode::BackendRuntimeRefused,
                format!(
                    "the space is not removed: {} of its runs are still noted on this backend \
                     ({}, under {}); a note that cannot be read counts as the space's and is \
                     named by `openseat admin status` and `openseat-hub check` with what to do",
                    runs.len(),
                    runs.iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", "),
                    self.settings
                        .layout
                        .data_dir()
                        .join(runs::RUNS_DIR)
                        .display()
                ),
            ));
        }
        // What builds of the space hold or left: their scratch trees and
        // containers, named by their notes (C138(9)).
        let building = self.builds_of_space(space)?;
        if !building.is_empty() {
            return Err(Error::new(
                ErrorCode::BackendRuntimeRefused,
                format!(
                    "the space is not removed: builds of its environments are still under way \
                     or being cleaned up ({})",
                    building.join(", ")
                ),
            ));
        }
        if let Some((uid, _)) = ids {
            // Its data directory too (C137(3)).
            let there = trees::space_dir_there(&live.maint, space, uid)
                .await
                .map_err(|e| self.maint_error("the space's data directory", e))?;
            if there {
                return Err(Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    "the space is not removed: its data directory is still there",
                ));
            }
        }
        if let Some((_, host)) = ids {
            let (run_i, run_h) = (self.host.trees.run_i.clone(), self.host.trees.run_h.clone());
            let found = maint::blocking(move || -> std::io::Result<Vec<String>> {
                let mut found = given_to(&run_i, host)?;
                found.extend(given_to(&run_h, host)?);
                Ok(found)
            })
            .await
            .map_err(|e| self.maint_error("the runtime directories", e))?
            .map_err(|e| self.owner_io_error("cannot read the runtime directories", &e))?;
            if !found.is_empty() {
                return Err(Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    format!(
                        "the space is not removed: {} runtime or socket directories still name \
                         its host id",
                        found.len()
                    ),
                ));
            }
        }
        Ok(())
    }

    /// The pass of the keep tags, in each housekeeping (§5, C81, C141,
    /// C144(2)): it repairs and removes; the tag is added when an id is
    /// chosen ([`Self::keep_now`]). Each needed id present without this
    /// installation's tag `localhost/openseat/keep/<installation>:<id>`
    /// gets it. This installation's tag of an id nothing needs any more is
    /// removed; another installation's tags are its own, also on the same
    /// id. An old-form tag `localhost/openseat/keep:<id>` this installation
    /// recorded is replaced: the new tag is added first, and the old one
    /// removed only once the new one is there; an old-form tag it did not
    /// record is left, and named once in the log. The Hub never removes an
    /// image. What the pass found absent, and present, is told to the
    /// records (`platform_changed` with `image_missing`).
    ///
    /// The runtime's list is read first; the ids needed are read after it.
    /// A tag of this installation's is removed only under its image's own
    /// lock, taken for writing without waiting ([`Self::keep_now`] holds
    /// it for reading), and never for an image a start chose after the
    /// pass began to read the ids needed: a tag added while the pass runs
    /// is never removed by it (I13, C148(3)). An unsure read removes nothing: records that
    /// cannot tell (`Unsupported`, which the Hub's records also answer for
    /// an empty list while versions exist), an empty list (a Hub opened on
    /// an empty or another database, IF4), an error, an unreadable record,
    /// or a failed list. `check` (`observe`) changes nothing.
    async fn keep_images(&self, live: &Live) -> Option<Error> {
        use super::images::{self as img, KEEP_REPO};
        if self.settings.observe {
            return None;
        }
        let listed = match live.client.images().await {
            Ok(listed) => listed,
            Err(e) => {
                return Some(self.api_error(
                    "the keep tags of images were left as they are: the runtime's images \
                     cannot be listed",
                    &e,
                ));
            }
        };
        // Read before the ids needed: a start that chooses an id after it
        // keeps that id's tag (I13).
        let from = self
            .keep_order
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let mut first = None;
        let needed = match self.records.images_needed().await {
            Ok(needed) => Some(needed),
            Err(e) if crate::error::Error::of(&e) == Some(crate::error::Error::Unsupported) => None,
            Err(e) => {
                return Some(Error::new(
                    e.code,
                    format!(
                        "the keep tags of images were left as they are: the image ids versions \
                         need cannot be read: {}",
                        e.message
                    ),
                ));
            }
        };
        let dir = self.settings.layout.data_dir().join(img::IMAGES_DIR);
        let read = {
            let dir = dir.clone();
            maint::blocking(move || img::read_keep_record(&dir)).await
        };
        let mut record = match read {
            Ok(Ok(record)) => record,
            Ok(Err(why)) => {
                return Some(Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    format!("the keep tags of images were left as they are: {why}"),
                ));
            }
            Err(e) => return Some(self.maint_error("the record of the keep tags", e)),
        };
        let pass = img::keep_pass(needed.as_deref(), &record.ids, &listed, &live.hub_label);
        if !pass.foreign.is_empty()
            && !self
                .foreign_tags_said
                .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            tracing::warn!(
                backend = %self.settings.name,
                "keep tags of the old form this Hub did not add are left as they are: {}. \
                 Another installation, or an earlier database of this one, added them; remove \
                 them with `podman untag` once nothing needs those images",
                pass.foreign
                    .iter()
                    .map(|(_, kept)| img::old_keep_tag(kept))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        // Records that cannot say: nothing is added or removed.
        let needed = needed?;
        if needed.is_empty()
            && !self
                .empty_said
                .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            tracing::info!(
                backend = %self.settings.name,
                "no stored version or environment needs an image: no keep tag is removed. A \
                 Hub opened on an empty or another database must not remove the tags of this \
                 data directory's installation; remove them with `podman untag` once nothing \
                 needs those images"
            );
        }
        let mut present = pass.present.clone();
        let mut absent = Vec::new();
        let mut tag = pass.tag.clone();
        // An id the list does not show is looked up by itself: only a
        // `404` makes it absent.
        for id in &pass.unlisted {
            match live.client.image_inspect(id).await {
                Ok(found) if found.id == *id => {
                    present.push(id.clone());
                    tag.push(id.clone());
                }
                Ok(_) => {}
                Err(ApiError::Status { code: 404, .. }) => absent.push(id.clone()),
                Err(e) => {
                    first.get_or_insert(
                        self.api_error("an image versions need cannot be looked up", &e),
                    );
                }
            }
        }
        let repo = img::keep_repo(&live.hub_label);
        let mut tagged_now = BTreeSet::new();
        for id in &tag {
            match live.client.tag(id, &repo, id).await {
                Ok(()) => {
                    tagged_now.insert(id.clone());
                }
                // Gone since the list: said absent, not an error.
                Err(ApiError::Status { code: 404, .. }) => {
                    present.retain(|p| p != id);
                    absent.push(id.clone());
                }
                Err(e) => {
                    first.get_or_insert(self.api_error("an image's keep tag was not added", &e));
                }
            }
        }
        // The old form replaced: removed only where the new tag is there
        // (it was, or was added just now), so the image is never without
        // one (C144(2)).
        let mut untag: Vec<img::Untag> = pass.untag.clone();
        for id in &pass.migrate {
            if !tag.contains(id) || tagged_now.contains(id) {
                untag.push(img::Untag {
                    image: id.clone(),
                    repo: KEEP_REPO.to_owned(),
                    tag: id.clone(),
                });
            }
        }
        let mut old_gone = BTreeSet::new();
        for gone in &untag {
            // This installation's tag is removed under the image's lock,
            // never while a start holds it, nor once a start chose the
            // image after the ids needed were read (C148(3)). An old-form
            // tag is not what a start looks for.
            let keep = (gone.repo != KEEP_REPO).then(|| self.image_keep(&gone.image));
            let removing = match &keep {
                None => None,
                Some(keep) => match Arc::clone(&keep.held).try_write_owned() {
                    Ok(removing)
                        if keep.chosen.load(std::sync::atomic::Ordering::SeqCst) <= from =>
                    {
                        Some(removing)
                    }
                    // Left for the next pass.
                    _ => continue,
                },
            };
            let untagged = live.client.untag(&gone.image, &gone.repo, &gone.tag).await;
            // Counted once the removal has returned, whatever it answered,
            // and before the image's lock is given up (C149(5)): a start
            // that read the count before this looks again under the lock,
            // and one that reads it after this looked after the removal.
            if removing.is_some() {
                self.untags
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            match untagged {
                Ok(()) | Err(ApiError::Status { code: 404, .. }) => {
                    if gone.repo == KEEP_REPO {
                        old_gone.insert(gone.tag.clone());
                    }
                }
                Err(e) => {
                    first.get_or_insert(self.api_error("an image's keep tag was not removed", &e));
                }
            }
        }
        // An old-form tag removed leaves the record, unless the same id
        // still has an old-form tag of this installation's elsewhere.
        let still: BTreeSet<&str> = untag
            .iter()
            .filter(|u| u.repo == KEEP_REPO && !old_gone.contains(&u.tag))
            .map(|u| u.tag.as_str())
            .collect();
        let before = record.clone();
        record
            .ids
            .retain(|id| !old_gone.contains(id) || still.contains(id.as_str()));
        if record != before {
            let written = maint::blocking(move || img::write_keep_record(&dir, &record)).await;
            match written {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    first.get_or_insert(io_error("the record of the keep tags", &e));
                }
                Err(e) => {
                    first.get_or_insert(self.maint_error("the record of the keep tags", e));
                }
            }
        }
        if !absent.is_empty() {
            tracing::warn!(
                backend = %self.settings.name,
                "the runtime no longer has the image(s) {} that stored versions need: their \
                 spaces show `platform_changed` (`image_missing`) and their instances do not \
                 start (`backend.image_missing`). Load the image again, or rebuild the spaces \
                 with `openseat admin rebuild --image <name>`",
                absent.join(", ")
            );
        }
        // The entries of images that are gone are dropped, unless a start
        // holds one now (C148(3)): the entry itself, or, once its decision
        // is made, only the image's lock (C149(5)).
        lock(&self.keeps).retain(|id, keep| {
            Arc::strong_count(keep) > 1
                || Arc::strong_count(&keep.held) > 1
                || listed.iter().any(|image| image.id == *id)
        });
        self.records
            .note_images(&self.settings.name, &absent, &present);
        first
    }

    async fn housekeeping_inner(&self, live: &Live) -> Result<()> {
        let mut first: Option<Error> = None;
        if let Err(e) = trees::housekeeping(&live.maint).await {
            first.get_or_insert(self.maint_error("the maintenance's housekeeping", e));
        }
        if let Some(now) = self.peer_now(live.runtime.0).await {
            self.compare_peer(&live.client, &live.hub_label, now).await;
        }
        match self.find_foreign(&live.client, &live.hub_label).await {
            Ok(foreign) => lock(&self.state).foreign = foreign,
            Err(e) => {
                first.get_or_insert(self.api_error("the runtime user's containers", &e));
            }
        }
        let listed = match live.client.list(HUB_LABEL, &live.hub_label).await {
            Ok(listed) => listed,
            Err(e) => return Err(first.unwrap_or_else(|| self.api_error("cannot list", &e))),
        };
        let starting = |name: &str| lock(&self.lifetimes).starting.contains_key(name);
        let mut names = BTreeSet::new();
        for container in &listed {
            let name = shown_name(container);
            names.insert(name.clone());
            let role = container.labels.get(ROLE_LABEL).map(String::as_str);
            let never_started = matches!(
                container.state.as_deref(),
                Some("created" | "configured" | "initialized")
            );
            // Containers that never started and that no start is making.
            if role == Some("instance") && never_started && !starting(&name) {
                if let Err(e) = live.client.delete(&container.id).await {
                    first.get_or_insert(self.api_error("a container left by a start", &e));
                }
                names.remove(&name);
            }
            // Probe containers (C134(6)): this object's that no
            // establishment holds, and those whose maker is gone.
            if matches!(role, Some("probe" | "selftest")) {
                let maker = container.labels.get(spec::MAKER_LABEL).map(String::as_str);
                let mine = maker == Some(self.maker.as_str());
                let held = establish_book(&self.probes).running.contains(&name);
                let gone =
                    !mine && maint::maker_gone(maker, Path::new("/proc"), &lifetime::kill_zero());
                if (mine && !held) || gone {
                    match live.client.delete(&container.id).await {
                        Ok(()) | Err(ApiError::Status { code: 404, .. }) => {
                            establish_book(&self.probes).left.remove(&name);
                        }
                        Err(e) => {
                            first.get_or_insert(self.api_error("a probe container", &e));
                        }
                    }
                }
            }
        }
        // Builds (4.3-G, C138(8)): their containers, notes, directories
        // and ids.
        if let Some(e) = self.builds_housekeeping(live).await {
            first.get_or_insert(e);
        }
        // The probes of a `check` before the first start (C137(5)), once
        // their maker is gone.
        if live.hub_label != CHECK_LABEL {
            match live.client.list(HUB_LABEL, CHECK_LABEL).await {
                Ok(checks) => {
                    for container in checks.iter().filter(|c| {
                        matches!(
                            c.labels.get(ROLE_LABEL).map(String::as_str),
                            Some("probe" | "selftest")
                        )
                    }) {
                        let maker = container.labels.get(spec::MAKER_LABEL).map(String::as_str);
                        if !maint::maker_gone(maker, Path::new("/proc"), &lifetime::kill_zero()) {
                            continue;
                        }
                        match live.client.delete(&container.id).await {
                            Ok(()) | Err(ApiError::Status { code: 404, .. }) => {}
                            Err(e) => {
                                first.get_or_insert(self.api_error("a probe of `check`", &e));
                            }
                        }
                    }
                }
                Err(e) => {
                    first.get_or_insert(self.api_error("the probes of `check`", &e));
                }
            }
        }
        // Counted probes the list no longer shows are gone.
        establish_book(&self.probes)
            .left
            .retain(|name| names.contains(name));
        // Runtime directories and bundle copies of instances no container
        // is left of; each looked up again just before it is removed, so a
        // start that began meanwhile keeps what it made (C134(7)).
        let run_i = self.host.trees.run_i.clone();
        let dirs = maint::blocking(move || crate::hub_dir::list(&run_i).unwrap_or_default())
            .await
            .unwrap_or_default();
        for dir in dirs {
            let Ok(id) = dir.parse::<InstanceId>() else {
                continue;
            };
            let name = container_name(&id);
            if !names.contains(&name)
                && !starting(&name)
                && self.gone(live, &name).await
                && self.noted_scope_ended(live, &dir).await
            {
                self.remove_run_dir(live, &dir).await;
            }
        }
        // The notes of deletes with force whose run directory is gone and
        // whose scope is empty: nothing is left to decide by them.
        let data_dir = self.settings.layout.data_dir().to_path_buf();
        let noted = maint::blocking(move || rundir::noted_deletes(&data_dir).unwrap_or_default())
            .await
            .unwrap_or_default();
        for id in noted {
            let name = match id.parse::<InstanceId>() {
                Ok(parsed) => container_name(&parsed),
                Err(_) => continue,
            };
            if !names.contains(&name)
                && !starting(&name)
                && std::fs::symlink_metadata(self.host.trees.run_i.join(&id)).is_err()
                && self.gone(live, &name).await
                && self.noted_scope_ended(live, &id).await
            {
                let data_dir = self.settings.layout.data_dir().to_path_buf();
                let _ = maint::blocking(move || rundir::forget_deleted(&data_dir, &id)).await;
            }
        }
        // The directories and logs of probes a crash left (F20): those of
        // no probe this entry counts, older than any probe runs, so that a
        // probe of `check` under way keeps its own.
        let (run_i, logs_dir) = (self.host.trees.run_i.clone(), self.host.trees.logs.clone());
        let held: BTreeSet<String> = establish_book(&self.probes).running.clone();
        let left = maint::blocking(move || probe_leftovers(&run_i, &logs_dir, &held))
            .await
            .unwrap_or_default();
        for (dir, is_dir) in left {
            if is_dir {
                self.remove_run_dir(live, &dir).await;
            } else {
                let _ = std::fs::remove_file(self.host.trees.logs.join(&dir));
            }
        }
        // Log files no container and no link of the Hub's names.
        for file in crate::hub_dir::list(&self.host.trees.logs).unwrap_or_default() {
            let Some(id) = file
                .strip_prefix("openseat-")
                .and_then(|rest| rest.split(".log").next())
                .and_then(|id| id.parse::<InstanceId>().ok())
            else {
                continue;
            };
            let link = logs::instance_log(&self.settings.layout, &id);
            let name = container_name(&id);
            if !names.contains(&name)
                && !starting(&name)
                && std::fs::symlink_metadata(&link).is_err()
                && self.gone(live, &name).await
            {
                let _ = std::fs::remove_file(self.host.trees.logs.join(&file));
            }
        }
        // Bundle copies no instance has (C134(7)).
        if let Err(e) = self.remove_orphan_bundles(live, &names).await {
            first.get_or_insert(e);
        }
        // The keep tags of the images versions need (piece 4.3-I, §5).
        if let Some(e) = self.keep_images(live).await {
            first.get_or_insert(e);
        }
        match first {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Whether Podman does not know the container `name`, looked up now.
    /// Whether instance `id` has no note of a delete with force whose
    /// scope may still hold a process (C137(2)): its runtime directory and
    /// its note are kept until the scope is empty.
    async fn noted_scope_ended(&self, live: &Live, id: &str) -> bool {
        let (data_dir, id) = (self.settings.layout.data_dir().to_path_buf(), id.to_owned());
        let noted = maint::blocking(move || rundir::read_deleted(&data_dir, &id))
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
        match noted {
            Ok(None) => true,
            Ok(Some((path, seen))) => {
                live.manager_cgroup
                    .as_deref()
                    .is_some_and(|m| lifetime::cgroup_below(&path, m))
                    && lifetime::scope_state(&self.host.cgroup_root, &path, seen)
                        == lifetime::Scope::Empty
            }
            Err(_) => false,
        }
    }

    async fn gone(&self, live: &Live, name: &str) -> bool {
        matches!(
            live.client.inspect(name).await,
            Err(ApiError::Status { code: 404, .. })
        )
    }

    /// The bundle copies `data/bundles/<space>/<instance>` whose instance
    /// has no container and no start under way: removed by maintenance.
    async fn remove_orphan_bundles(&self, live: &Live, names: &BTreeSet<String>) -> Result<()> {
        let root = self.host.trees.data.join("bundles");
        let found = maint::blocking(move || -> Vec<(SpaceId, String)> {
            let mut out = Vec::new();
            for space in crate::hub_dir::list(&root).unwrap_or_default() {
                let Ok(space_id) = space.parse::<SpaceId>() else {
                    continue;
                };
                for copy in crate::hub_dir::list(&root.join(&space)).unwrap_or_default() {
                    if copy.parse::<InstanceId>().is_ok() {
                        out.push((space_id, copy));
                    }
                }
            }
            out
        })
        .await
        .unwrap_or_default();
        for (space, copy) in found {
            let name = format!("openseat-{copy}");
            if names.contains(&name)
                || lock(&self.lifetimes).starting.contains_key(&name)
                || !self.gone(live, &name).await
            {
                continue;
            }
            live.maint
                .run_ok(
                    &MaintOp::Remove { name: copy },
                    &Tree::Bundles(space),
                    None,
                    trees::SHORT_LIMIT,
                )
                .await
                .map_err(|e| self.maint_error("a bundle copy no instance has", e))?;
        }
        Ok(())
    }
}

/// How old a probe's directory or log is before the housekeeping takes it
/// for one a crash left: longer than any probe container runs.
const PROBE_LEFT_AGE: Duration = Duration::from_secs(15 * 60);

/// The runtime directories (`true`) and logs (`false`) of probes that are
/// older than [`PROBE_LEFT_AGE`] and not of a probe in `held`.
fn probe_leftovers(run_i: &Path, logs: &Path, held: &BTreeSet<String>) -> Vec<(String, bool)> {
    let old = |path: &Path| {
        std::fs::symlink_metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > PROBE_LEFT_AGE)
    };
    let probe = |name: &str| {
        (name.starts_with("openseat-probe-") || name.starts_with("openseat-peer-"))
            && !held.contains(name)
    };
    let mut out = Vec::new();
    for name in crate::hub_dir::list(run_i).unwrap_or_default() {
        if probe(&name) && old(&run_i.join(&name)) {
            out.push((name, true));
        }
    }
    for file in crate::hub_dir::list(logs).unwrap_or_default() {
        if file
            .strip_suffix(".log")
            .is_some_and(|name| probe(name) && old(&logs.join(&file)))
        {
            out.push((file, false));
        }
    }
    out
}

/// The probe book, locked.
fn establish_book(
    b: &Mutex<establish::ProbeBook>,
) -> std::sync::MutexGuard<'_, establish::ProbeBook> {
    b.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A listed container's name, or its id.
fn shown_name(c: &api::ContainerSummary) -> String {
    c.names
        .first()
        .map(|n| n.trim_start_matches('/').to_owned())
        .unwrap_or_else(|| c.id.clone())
}

/// Whether a container runs as the container-side id `uid`.
fn runs_as(found: &ContainerInspect, uid: u32) -> bool {
    found.config.user.split(':').next() == Some(uid.to_string().as_str())
}

/// The key of an environment, from the Hub's path of it (its last part).
fn env_key(path: &Path) -> Option<String> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let key = path.file_name()?.to_str()?;
    maint::is_name(key).then(|| key.to_owned())
}

/// The entries of `root` whose access-control list names `host`.
fn given_to(root: &Path, host: u32) -> std::io::Result<Vec<String>> {
    given_to_read(root, host, |path| {
        rundir::read_acl(path, "system.posix_acl_access")
    })
}

fn given_to_read(
    root: &Path,
    host: u32,
    read: impl Fn(&Path) -> std::io::Result<Vec<u8>>,
) -> std::io::Result<Vec<String>> {
    let mut found = Vec::new();
    for name in crate::hub_dir::list(root)? {
        // Only a missing list or a missing path is absence; any other
        // error fails the listing (C137(2)): not seen is not gone.
        let list = match read(&root.join(&name)) {
            Ok(list) => list,
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(rustix::io::Errno::NODATA.raw_os_error()) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        };
        let Some(users) = rundir::named_users(&list) else {
            return Err(std::io::Error::other(format!(
                "the access-control list of `{name}` cannot be read as one"
            )));
        };
        if users.iter().any(|(id, _)| *id == host) {
            found.push(name);
        }
    }
    Ok(found)
}

/// One pass of the log watcher over `logs`: each container's log file.
pub fn rotate_logs(logs: &Path) {
    for name in crate::hub_dir::list(logs).unwrap_or_default() {
        if name.ends_with(".log") {
            let _ = logs::rotate_tail(&logs.join(name), LOG_MAX_BYTES, LOG_KEEP);
        }
    }
}

impl Backend for PodmanBackend {
    fn capabilities(&self) -> Capabilities {
        let state = lock(&self.state);
        let mut caps = Capabilities::uniform(KIND, &Established::pending("not established yet"));
        caps.protections = state.protections.clone();
        caps.location = Location::Node;
        caps.moving_deadline = true;
        caps.listen_modes = vec![ListenMode::Unix];
        caps.storage = Storage::Path;
        caps.output = Output::File;
        caps.file_work = FileWork::Workload;
        caps.platforms = self
            .settings
            .images
            .iter()
            .map(|i| i.name.clone())
            .collect();
        caps.testing_only = false;
        let open: Vec<&str> = caps
            .protections
            .iter()
            .filter(|r| {
                matches!(
                    r.instances,
                    Established::Missing { .. } | Established::Partial { .. }
                )
            })
            .map(|r| r.protection.as_str())
            .collect();
        if !open.is_empty() {
            caps.warning = Some(format!(
                "the probes found {} missing on this host; `openseat-hub check` names each \
                 attempt",
                open.join(", ")
            ));
        }
        let mut note: Vec<String> = state.warnings.clone();
        note.extend(state.peer_changed.clone());
        note.extend(state.allow_refused.clone());
        if !state.foreign.is_empty() {
            let shown: Vec<String> = state
                .foreign
                .iter()
                .map(|(name, space)| match space {
                    Some(space) => format!("{name} (space {space})"),
                    None => name.clone(),
                })
                .collect();
            note.push(format!(
                "containers of the runtime user carry the Hub's labels with another \
                 installation id: {}. They are never adopted; a space they name neither starts \
                 nor is removed while they are there. Root removes them as the runtime user \
                 (podman rm -f) once they are known to be no Hub's",
                shown.join(", ")
            ));
        }
        if let Some(sources) = state.sources {
            note.push(format!(
                "the loss of an instance is decided from: {}",
                sources.names()
            ));
        }
        caps.note = (!note.is_empty()).then(|| note.join("\n"));
        caps
    }

    async fn volume_support(&self) -> VolumeSupport {
        self.volume_support_here().await
    }

    async fn create_volume(
        &self,
        id: VolumeId,
        quota: u64,
        hard: bool,
        group: Option<u32>,
    ) -> Result<MadeVolume> {
        self.make_volume(id, quota, hard, group).await
    }

    async fn resize_volume(&self, id: VolumeId, quota: u64, hard: bool) -> Result<()> {
        self.set_volume_quota(id, quota, hard).await
    }

    async fn measure_volume(&self, id: VolumeId) -> Result<VolumeUse> {
        self.volume_use(id).await
    }

    async fn remove_volume(&self, id: VolumeId) -> Result<bool> {
        self.take_volume_away(id).await
    }

    async fn prepare(&self, spec: EnvironmentSpec, log: LogSink) -> Result<EnvironmentRef> {
        let _working = self.work_on(spec.space_id, "a build for the space").await?;
        self.prepare_env(spec, log).await
    }

    async fn start(&self, spec: InstanceSpec) -> Result<InstanceRef> {
        let live = self.live()?;
        let name = container_name(&spec.instance_id);
        {
            let mut lifetimes = lock(&self.lifetimes);
            if lifetimes.removing.contains_key(&spec.space_id) {
                return Err(Error::new(
                    ErrorCode::BackendRuntimeRefused,
                    "the space is being removed: nothing of it starts",
                ));
            }
            // An id is used once: a start of an id that another start is
            // making is refused here, and touches nothing of it (A2 of
            // the sixth run on a real Podman).
            if lifetimes.starting.contains_key(&name)
                || lifetimes.owners.contains_key(&spec.instance_id)
            {
                return Err(id_in_use(&spec.instance_id));
            }
            // An operation of a move under way is seen here, under the
            // lock it takes its hold with; one that begins later sees this
            // start (KF3), and one that ended left its note or its neutral
            // form, which the look below sees (C145(1)).
            if lifetimes.moving.contains(&spec.space_id) {
                return Err(crate::error::busy(
                    "space",
                    "a start of the space waits: an operation of the space's move runs on this \
                     backend",
                ));
            }
            lifetimes.starting.insert(name.clone(), spec.space_id);
        }
        if let Err(e) = self.not_moving(spec.space_id, "a start of the space").await {
            lock(&self.lifetimes).starting.remove(&name);
            return Err(e);
        }
        let started = self.start_inner(&live, &spec).await;
        lock(&self.lifetimes).starting.remove(&name);
        match started {
            Err(e) if self.lost_environment(&spec.env_path, &e).await => Err(
                crate::error::mark_start_no_crash(crate::error::environment_missing_unmarked()),
            ),
            started => started,
        }
    }

    async fn stop(&self, instance: &InstanceRef, grace: Duration) -> Result<()> {
        let live = self.live()?;
        self.stop_inner(&live, instance, grace).await
    }

    async fn list(&self) -> Result<Vec<ListedInstance>> {
        let live = self.live()?;
        let listed = live
            .client
            .list(HUB_LABEL, &live.hub_label)
            .await
            .map_err(|e| self.api_error("the instances cannot be listed", &e))?;
        let mut out = Vec::new();
        for container in listed
            .iter()
            .filter(|c| c.labels.get(ROLE_LABEL).map(String::as_str) == Some("instance"))
        {
            let metadata = Self::metadata(&container.labels);
            let Some(id) = container
                .labels
                .get(INSTANCE_LABEL)
                .and_then(|i| i.parse::<InstanceId>().ok())
            else {
                continue;
            };
            let instance = InstanceRef::new(id);
            let status = match self.status_inner(&live, &instance).await {
                Ok(status) => status,
                // Not decided: kept, as one that is not ready.
                Err(e)
                    if crate::error::Error::of(&e)
                        .is_some_and(|k| matches!(k, crate::error::Error::Busy(_))) =>
                {
                    Status::Starting
                }
                Err(e) if e.code == ErrorCode::InstanceLost => continue,
                Err(e) => return Err(e),
            };
            out.push(ListedInstance {
                instance,
                metadata,
                status,
            });
        }
        out.sort_by(|a, b| a.instance.instance_id.cmp(&b.instance.instance_id));
        Ok(out)
    }

    async fn status(&self, instance: &InstanceRef) -> Result<Status> {
        let live = self.live()?;
        self.status_inner(&live, instance).await
    }

    async fn probe(&self, instance: &InstanceRef, check: &Check) -> ProbeResult {
        let live = match self.live() {
            Ok(live) => live,
            Err(e) => return ProbeResult::Failed(e.message),
        };
        let owner = match self.owner(&live, instance).await {
            Ok(owner) => owner,
            Err(e) => {
                return ProbeResult::Failed(format!(
                    "cannot connect to the instance: {}",
                    e.message
                ));
            }
        };
        let dir = self.host.trees.run_i.join(instance.instance_id.as_str());
        crate::probe::probe_socket(&dir, SOCKET_NAME, Owner::Uid(owner), check).await
    }

    async fn connect(&self, instance: &InstanceRef) -> Result<BoxStream> {
        let live = self.live()?;
        let dir = self.host.trees.run_i.join(instance.instance_id.as_str());
        if !dir.exists() {
            return Err(unknown_instance(instance));
        }
        let owner = self.owner(&live, instance).await?;
        connect::connect(&dir, SOCKET_NAME, Owner::Uid(owner))
            .await
            .map_err(|e| {
                Error::new(
                    ErrorCode::InstanceLost,
                    format!("cannot connect to instance `{instance}`: {e}"),
                )
            })
            .map(crate::backend::boxed)
    }

    async fn logs(
        &self,
        instance: &InstanceRef,
        from_offset: u64,
        follow: bool,
    ) -> Result<LogStream> {
        let link = logs::instance_log(&self.settings.layout, &instance.instance_id);
        if std::fs::symlink_metadata(&link).is_err()
            && !self
                .host
                .trees
                .run_i
                .join(instance.instance_id.as_str())
                .exists()
        {
            return Err(unknown_instance(instance));
        }
        Ok(logs::read(link, from_offset, follow))
    }

    async fn prepare_space(&self, space: SpaceId) -> Result<PathBuf> {
        let live = self.live()?;
        // A removal is whole (C137(3)).
        self.not_removing(space)?;
        let _working = self
            .work_on(space, "the preparation of the space's data")
            .await?;
        let (uid, _) = self.space_ids(&live, space).await?;
        self.not_removing(space)?;
        trees::prepare_space(&live.maint, space, uid)
            .await
            .map_err(|e| self.maint_error("the space's data directory", e))
    }

    async fn remove_space(&self, space: SpaceId) -> Result<()> {
        let live = self.live()?;
        // Marked from the first step to the last, also when the call is
        // dropped (C134(3)).
        struct Removing<'a>(&'a Mutex<Lifetimes>, SpaceId);
        impl Drop for Removing<'_> {
            fn drop(&mut self) {
                let mut lifetimes = lock(self.0);
                if let Some(n) = lifetimes.removing.get_mut(&self.1) {
                    *n -= 1;
                    if *n == 0 {
                        lifetimes.removing.remove(&self.1);
                    }
                }
            }
        }
        *lock(&self.lifetimes).removing.entry(space).or_insert(0) += 1;
        let _mark = Removing(&self.lifetimes, space);
        // A move noted here settles first; a note of a space the records
        // no longer know goes with its data (C142(7)).
        let noted = self.removal_with_note(space).await?;
        self.remove_space_inner(&live, space).await?;
        if noted {
            self.forget_move_note(space).await?;
        }
        Ok(())
    }

    fn move_run_deadline(
        &self,
        run: &RunRef,
        deadline: Duration,
        grace: Duration,
    ) -> impl Future<Output = Result<crate::backend::DeadlineSet>> + Send {
        let _ = grace;
        let dir = self.host.trees.run_h.join(run.instance_id.as_str());
        self.write_deadline_in(dir, deadline)
    }

    fn move_instance_deadline(
        &self,
        instance: &InstanceRef,
        deadline: Duration,
        grace: Duration,
    ) -> impl Future<Output = Result<crate::backend::DeadlineSet>> + Send {
        let _ = grace;
        let dir = self.host.trees.run_h.join(instance.instance_id.as_str());
        self.write_deadline_in(dir, deadline)
    }

    fn deadline_before_start(&self, instance: &InstanceId, deadline: Duration, grace: Duration) {
        let _ = grace;
        self.first_deadlines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(instance.to_string(), deadline);
    }

    async fn start_run(&self, spec: RunSpec) -> Result<RunRef> {
        self.start_run_kind(spec).await
    }

    async fn run_status(&self, run: &RunRef) -> Result<RunStatus> {
        self.run_status_kind(run).await
    }

    async fn run_was_started(&self, run: &RunRef) -> Option<bool> {
        self.run_was_started_kind(run).await
    }

    fn runtime_refusal(&self) -> Option<String> {
        lock(&self.state)
            .sources
            .is_some_and(|s| s.none())
            .then(|| SOURCES_NONE.to_owned())
    }

    // The run's note: written before anything of the run is made, in the
    // Hub's data directory, and removed last of what the run made. The
    // kind itself removes it only after a start that failed before its
    // mark, of which nothing ran; after the mark the note stays until
    // the Hub asks for the run's removal (C154(1)).
    fn start_record_lasts(&self) -> bool {
        true
    }

    fn runtime_test(&self) -> bool {
        let state = lock(&self.state);
        state.sources.is_some_and(|s| s.none()) && state.test == TestStart::Offered
    }

    async fn retry_runtime(&self) -> Result<()> {
        self.retry_sources().await
    }

    async fn stop_run(&self, run: &RunRef, grace: Duration) -> Result<()> {
        self.stop_run_kind(run, grace).await
    }

    async fn finish_run(&self, run: &RunRef, keep_output: bool) -> Result<RunFinished> {
        self.finish_run_kind(run, keep_output).await
    }

    async fn remove_run(&self, run: &RunRef) -> Result<()> {
        self.remove_run_kind(run).await
    }

    async fn hub_socket_dir(
        &self,
        space: SpaceId,
        instance: &InstanceId,
    ) -> Result<HubSocketPlace> {
        let live = self.live()?;
        self.not_removing(space)?;
        let (_, host) = self.space_ids(&live, space).await?;
        self.not_removing(space)?;
        let (run_h, name, runtime_uid) = (
            self.host.trees.run_h.clone(),
            instance.as_str().to_owned(),
            live.runtime.0,
        );
        maint::blocking(move || rundir::make_socket_dir(&run_h, &name, runtime_uid, host))
            .await
            .map_err(|e| self.maint_error("the unit's Hub socket directory", e))?
            .map_err(|e| io_error("cannot create the unit's Hub socket directory", &e))?;
        Ok(HubSocketPlace::local(
            self.host.trees.run_h.join(instance.as_str()),
            host,
        ))
    }

    async fn remove_hub_socket_dir(&self, instance: &InstanceId) -> Result<()> {
        let (run_h, name) = (self.host.trees.run_h.clone(), instance.as_str().to_owned());
        maint::blocking(move || rundir::remove(&run_h, &name))
            .await
            .map_err(|e| self.maint_error("the unit's Hub socket directory", e))?
            .map_err(|e| io_error("cannot remove the unit's Hub socket directory", &e))
    }

    async fn hub_socket_dirs(&self) -> Result<Vec<InstanceId>> {
        Ok(crate::hub_dir::list(&self.host.trees.run_h)
            .map_err(|e| io_error("cannot read the Hub socket directories", &e))?
            .into_iter()
            .filter_map(|name| name.parse().ok())
            .collect())
    }

    // A move also prepares a space and removes one (C160(1)). The two
    // operations serve deployments, runs and deletions too, and answer
    // those as they are; the error of one that a move asked for passes
    // the same rule as the five below.
    fn move_refusal(&self, asked: &str, space: SpaceId, error: Error) -> Error {
        match self.move_answer(asked, Some(space), Err::<(), _>(error)) {
            Err(error) => error,
            // `move_answer` answers an error with an error.
            Ok(()) => Error::new(ErrorCode::BackendRuntimeRefused, asked.to_owned()),
        }
    }

    // The five operations of a move. Each answer leaves through
    // `move_answer`, which takes the paths of the host out of a refusal
    // (C159(1)).
    async fn space_data_empty(&self, space: SpaceId) -> Result<bool> {
        let answer = self.space_data_empty_kind(space).await;
        self.move_answer("the look at the space's data", Some(space), answer)
    }

    async fn hand_over_space(&self, space: SpaceId) -> Result<()> {
        let answer = self.hand_over_space_kind(space).await;
        self.move_answer("the hand-over of the space's data", Some(space), answer)
    }

    async fn take_space(&self, space: SpaceId) -> Result<PathBuf> {
        let answer = self.take_space_kind(space).await;
        self.move_answer("the take of the space's data", Some(space), answer)
    }

    async fn space_data_size(&self, space: SpaceId) -> Result<Option<u64>> {
        let answer = self.space_data_size_kind(space).await;
        self.move_answer("the count of the space's data", Some(space), answer)
    }

    async fn room_for_move(&self, bytes: u64) -> Result<()> {
        let answer = self.room_for_move_kind(bytes).await;
        self.move_answer("the look at the room for a move", None, answer)
    }

    async fn establish(&self) -> Result<Capabilities> {
        let established = self.establish_inner().await;
        if let Err(e) = &established {
            self.not_established(e);
        }
        established
    }

    /// One pass at a time; a pass while one runs does nothing.
    async fn housekeeping(&self) -> Result<()> {
        let Ok(_one) = self.housekeeping.try_lock() else {
            return Ok(());
        };
        let Ok(live) = self.live() else {
            return Ok(());
        };
        self.housekeeping_inner(&live).await
    }

    fn kind_version(&self) -> String {
        lock(&self.state).kind_version.clone()
    }

    /// The cheap checks, then the record compared (C83, C134(5)): the
    /// record is taken only when the Hub's version and the record's key
    /// ([`PodmanBackend::record_key`]: Podman's and the set-up's
    /// versions, the set-up's files, the entry, the host's addresses, the
    /// user manager's start) are unchanged, and when every protection it
    /// holds was `Tested` or `Derived` and `allow` was not refused: an
    /// answer that was missing, refused or unknown is tried again at every
    /// start. Anything else, a check that does not pass included, probes.
    async fn establish_needed(&self, last: Option<LastEstablished>) -> bool {
        let Some(last) = last else {
            // `check --again` gives no record (C83): its images are
            // examined again too, and it stores nothing (C138(6)).
            if self.settings.observe {
                self.examine_again
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
            return true;
        };
        if last.hub_version != openseat_types::VERSION || last.capabilities.kind != KIND {
            return true;
        }
        // The builds' protections are probed since C138(7): a record that
        // derived them from the instances' is not taken.
        // The runs' column since C139(2): a record without one (an earlier
        // release's, read as pending), or whose run-shaped attempts were
        // not made, is not taken. A record of C139 whose runs'
        // `resource_limits` was `partial` for the runs' trees is not taken
        // either: since C140(1) it is decided again, and present.
        let runs_settled = |r: &crate::backend::ProtectionReport| {
            use crate::backend::{Established, Protection};
            match r.protection {
                Protection::FsIsolation | Protection::PeerIsolation => {
                    matches!(r.runs, Established::Tested)
                }
                _ => r.runs.is_present(),
            }
        };
        let settled = last.capabilities.protections.iter().all(|r| {
            let build_tested = r.protection == crate::backend::Protection::SurvivesHubRestart
                || matches!(r.builds, crate::backend::Established::Tested);
            build_tested
                && runs_settled(r)
                && [&r.instances, &r.builds].iter().all(|e| {
                    matches!(
                        e,
                        crate::backend::Established::Tested
                            | crate::backend::Established::Derived { .. }
                    )
                })
        });
        let allow_refused = last
            .capabilities
            .note
            .as_deref()
            .is_some_and(|n| n.contains(ALLOW_REFUSED));
        if !settled || allow_refused {
            return true;
        }
        let Ok(checked) = check::run(&self.host, &self.settings.podman).await else {
            return true;
        };
        match self.record_key(&checked).await {
            Some(now) if now == last.kind_version => {}
            _ => return true,
        }
        lock(&self.state).adopted = Some(last);
        false
    }

    fn attempts(&self) -> Option<Vec<ProbeCheck>> {
        lock(&self.state).attempts.clone()
    }

    /// The notes of runs and of builds that cannot be read (C139(5)).
    async fn unreadable_notes(&self) -> Vec<String> {
        let data = self.settings.layout.data_dir().to_path_buf();
        let mut out = maint::blocking(move || runs::unreadable_notes(&data))
            .await
            .unwrap_or_else(|e| vec![format!("the notes of runs cannot be looked at: {e}")]);
        // The notes of builds are few small files, read as the housekeeping
        // reads them.
        let records = self.build_records_dir();
        out.extend(
            maint::blocking(move || build::unreadable_build_notes_in(&records))
                .await
                .unwrap_or_else(|e| vec![format!("the notes of builds cannot be looked at: {e}")]),
        );
        out.extend(self.move_notes_to_name().await);
        out
    }

    /// Each configured image in the order of the configuration (piece
    /// 4.3-G, [`super::images`], C138(3), (4)): its reference resolved to
    /// an id, the id admitted, and its verdict: the record's when its
    /// inputs are today's, else a self-test with the record's entry (the
    /// entry as first seen). An image the runtime does not hold has no id.
    /// A failed call of the runtime fails the whole answer: an image not
    /// seen is not gone (C134(1)). Two entries that resolve to one id are
    /// refused, naming both. `check` stores nothing.
    async fn images(&self) -> Result<Vec<FoundImage>> {
        // One examination at a time (IF5): a second request waits, and
        // finds the verdict the first stored instead of testing the same
        // id again.
        let _one = self.examining.lock().await;
        self.images_with(true).await
    }

    /// As [`Self::images`], and starts no container: an id not examined is
    /// shown as such (`examined` false), for `admin images` (C141(4)).
    async fn images_listed(&self) -> Result<Vec<FoundImage>> {
        self.images_with(false).await
    }
}

impl PodmanBackend {
    /// Writes the moving deadline of a unit whose Hub socket directory is
    /// `dir` (a run's, or an instance's: C91, C75). The shim of a
    /// container that was made without the means to read the file, an
    /// earlier release's, left no note in the directory, and nothing is
    /// armed for it (C153(1)); a directory that is not there, yet or any
    /// more, holds no deadline either (C151(1)).
    fn write_deadline_in(
        &self,
        dir: PathBuf,
        deadline: Duration,
    ) -> impl Future<Output = Result<crate::backend::DeadlineSet>> + Send {
        use crate::backend::DeadlineSet;
        async move {
            if !dir.join(runs::DEADLINE_NOTE).exists() {
                return Ok(DeadlineSet::NotGoing);
            }
            let written =
                tokio::task::spawn_blocking(move || runs::write_moving_deadline(&dir, deadline))
                    .await
                    .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
            match written {
                Ok(()) => Ok(DeadlineSet::Armed),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DeadlineSet::NotGoing),
                Err(e) => Err(io_error("cannot write the deadline", &e)),
            }
        }
    }

    /// The images; `examine`: a self-test for an id not yet examined.
    /// Under `check` the keep tags this installation did not add are named
    /// on the first image (C141(2)).
    async fn images_with(&self, examine: bool) -> Result<Vec<FoundImage>> {
        use super::images::{self as img, ImageRecord, Verdict};
        use openseat_types::api::images::ImageState;
        let live = self.live()?;
        let dir = self.settings.layout.data_dir().join(img::IMAGES_DIR);
        let host = (std::env::consts::ARCH, std::env::consts::OS);
        let again = self
            .examine_again
            .load(std::sync::atomic::Ordering::Relaxed);
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        let mut out = Vec::new();
        for image in &self.settings.images {
            let found_image = |entry: &ImageConfig,
                               id: Option<String>,
                               platform: Option<crate::env::Platform>,
                               why: Option<String>| FoundImage {
                name: image.name.clone(),
                reference: image.reference.clone(),
                id,
                platform,
                state: if why.is_none() {
                    ImageState::Usable
                } else {
                    ImageState::Unusable
                },
                reason: why,
                interpreters: openseat_types::config::InterpretersConfig {
                    python: entry.python.clone(),
                    r: entry.r.clone(),
                    rust: Vec::new(),
                    elixir: Vec::new(),
                },
                tools: entry.tools.clone(),
                r_platform: entry.r_platform.clone(),
                undecided: false,
                notes: Vec::new(),
                problems: Vec::new(),
                examined: true,
            };
            let found = match live.client.image_inspect(&image.reference).await {
                Ok(found) => found,
                Err(ApiError::Status { code: 404, .. }) => {
                    out.push(found_image(
                        image,
                        None,
                        None,
                        Some(format!(
                            "`{}` is not in the runtime user's image storage; nothing is \
                             pulled. Load or build it as the runtime user",
                            image.reference
                        )),
                    ));
                    continue;
                }
                Err(e) => return Err(self.api_error("cannot inspect a configured image", &e)),
            };
            if let Some(other) = seen.insert(found.id.clone(), image.name.clone()) {
                return Err(Error::new(
                    ErrorCode::BackendImageUnusable,
                    format!(
                        "the `[[images]]` entries `{other}` and `{}` of the backend `{}` refer \
                         to one image id ({}); each entry needs an image of its own. Correct \
                         the configuration",
                        image.name,
                        self.settings.name,
                        &found.id[..12.min(found.id.len())]
                    ),
                ));
            }
            if let Err(e) = api::check_image(&found) {
                out.push(found_image(
                    image,
                    Some(found.id.clone()),
                    None,
                    Some(e.to_string()),
                ));
                continue;
            }
            // The record of the id: its entry as first seen wins (C81,
            // C138(4)); an unreadable one is examined again.
            let recorded = match img::read_record(&dir, &found.id) {
                Ok(recorded) => recorded,
                Err(why) => {
                    tracing::warn!(backend = %self.settings.name, "{why}; examined again");
                    None
                }
            };
            let entry = recorded
                .as_ref()
                .map_or_else(|| image.clone(), |r| r.entry.clone());
            let mut notes = Vec::new();
            if let Some(differs) = recorded.as_ref().and_then(|r| img::differs(r, image)) {
                if lock(&self.said).insert(found.id.clone()) {
                    tracing::warn!(backend = %self.settings.name, "{differs}");
                }
                notes.push(differs);
            }
            let inputs = img::inputs(&entry, host);
            let kept = recorded
                .as_ref()
                .filter(|r| !again && r.inputs == inputs)
                .map(|r| r.verdict.clone());
            // Not recorded, and never written as unusable: a later look tries
            // again (C138(4)).
            let undecided = |why: String, notes: Vec<String>| {
                let mut undecided = found_image(
                    &entry,
                    Some(found.id.clone()),
                    None,
                    Some(format!("its self-test could not run: {why}")),
                );
                undecided.undecided = true;
                undecided.notes = notes;
                undecided
            };
            let slow = lock(&self.undecided_images).get(&found.id, &inputs, Instant::now());
            let verdict = match kept {
                Some(verdict) => verdict,
                None if !again && slow.is_some() => {
                    out.push(undecided(slow.unwrap_or_default(), notes));
                    continue;
                }
                None if !examine => {
                    let mut not_yet = found_image(
                        &entry,
                        Some(found.id.clone()),
                        None,
                        Some(
                            "not examined yet: its self-test runs at the next deployment to \
                             this backend, at the next start of the Hub, or under \
                             `openseat-hub check`"
                                .to_owned(),
                        ),
                    );
                    not_yet.undecided = true;
                    not_yet.examined = false;
                    not_yet.notes = notes;
                    out.push(not_yet);
                    continue;
                }
                None => {
                    let test = self.self_test(&live);
                    match test
                        .run(&found.id, image_env(&found.config.env), &entry)
                        .await
                    {
                        Ok(answer) => {
                            let arch_and_os = (&*found.architecture, &*found.os);
                            let verdict =
                                match img::judge(answer.as_ref(), &entry, arch_and_os, host) {
                                    Ok(platform) => Verdict::Usable { platform },
                                    Err(failure) if failure.undecided => {
                                        lock(&self.undecided_images).put(
                                            &found.id,
                                            &inputs,
                                            Instant::now(),
                                            failure.why.clone(),
                                        );
                                        out.push(undecided(failure.why, notes));
                                        continue;
                                    }
                                    Err(failure) => Verdict::Unusable {
                                        reason: failure.why,
                                    },
                                };
                            if !self.settings.observe {
                                let record = ImageRecord {
                                    id: found.id.clone(),
                                    entry: entry.clone(),
                                    inputs,
                                    verdict: verdict.clone(),
                                };
                                if let Err(e) = img::write_record(&dir, &record) {
                                    tracing::warn!(
                                        backend = %self.settings.name,
                                        "the record of the image {} cannot be written: {e}",
                                        found.id
                                    );
                                }
                            }
                            verdict
                        }
                        Err(Undecided::Unavailable(why)) => {
                            return Err(Error::new(
                                ErrorCode::BackendRuntimeUnavailable,
                                format!("the self-test of the image `{}`: {why}", image.name),
                            ));
                        }
                        Err(Undecided::Refused(why) | Undecided::Failed(why)) => {
                            out.push(undecided(why, notes));
                            continue;
                        }
                    }
                }
            };
            let mut reported = match verdict {
                Verdict::Usable { platform } => {
                    found_image(&entry, Some(found.id.clone()), Some(platform), None)
                }
                Verdict::Unusable { reason } => {
                    found_image(&entry, Some(found.id.clone()), None, Some(reason))
                }
            };
            reported.notes = notes;
            if !image.rust.is_empty() {
                // Until the kind builds Rust, as `kubernetes` says it.
                reported.notes.push(
                    "its `rust` is not used yet: a `podman` backend builds no Rust in this release"
                        .to_owned(),
                );
            }
            if reported.state == ImageState::Usable && !image.rust.is_empty() {
                // The toolchains are those the entry lists now: each is asked
                // in the image, and its answer has a file of its own (RS10).
                match self
                    .look_for_programs(&live, &found, &image.rust, examine)
                    .await
                {
                    Ok(Some(programs)) => {
                        let offer = programs.offer();
                        reported.interpreters.rust = offer.usable;
                        reported.problems.extend(offer.problems);
                        reported.notes.extend(offer.notes);
                    }
                    Ok(None) => reported.notes.push(
                        "its Rust toolchains are not examined yet: a self-test looks at them at \
                         the next deployment to this backend, at the next start of the Hub, or \
                         under `openseat-hub check`"
                            .to_owned(),
                    ),
                    Err(e) => reported.problems.push(format!(
                        "its Rust toolchains cannot be used now: {}",
                        e.message
                    )),
                }
            }
            out.push(reported);
        }
        if self.settings.observe
            && let Some(first) = out.first_mut()
            && let Ok(listed) = live.client.images().await
            && let Ok(record) = img::read_keep_record(&dir)
        {
            let foreign = img::keep_pass(None, &record.ids, &listed, &live.hub_label).foreign;
            if !foreign.is_empty() {
                let tags: BTreeSet<String> = foreign
                    .iter()
                    .map(|(_, kept)| img::old_keep_tag(kept))
                    .collect();
                first.notes.push(format!(
                    "keep tags of the old form this Hub did not add are left as they are: \
                     {}. Another installation, or an earlier database of this one, added \
                     them; remove them with `podman untag` once nothing needs those images",
                    tags.into_iter().collect::<Vec<_>>().join(", ")
                ));
            }
        }
        Ok(out)
    }
}

impl PodmanBackend {
    /// What the image `id` has for programs, examined now if it was not
    /// (RS10). The toolchains are those the `[[images]]` entry of the image
    /// lists, or, when no entry refers to it any more, those it was examined
    /// with.
    pub async fn programs_of(&self, id: &str) -> Result<super::programs::ImagePrograms> {
        let _one = self.examining.lock().await;
        let live = self.live()?;
        let found = live.client.image_inspect(id).await.map_err(|e| match e {
            ApiError::Status { code: 404, .. } => Error::new(
                ErrorCode::BackendImageMissing,
                format!(
                    "the image `{}` is not in the runtime user's image storage, and nothing is \
                     pulled. Load or build it as the runtime user, or deploy again so that \
                     another image is chosen",
                    id.escape_default()
                ),
            ),
            e => self.api_error("cannot inspect the image", &e),
        })?;
        let mut rust = None;
        for image in &self.settings.images {
            match live.client.image_inspect(&image.reference).await {
                Ok(other) if other.id == found.id => {
                    rust = Some(image.rust.clone());
                    break;
                }
                Ok(_) | Err(ApiError::Status { code: 404, .. }) => {}
                Err(e) => return Err(self.api_error("cannot inspect a configured image", &e)),
            }
        }
        let rust = match rust {
            Some(rust) => rust,
            // Which they were is in the file alone: one that cannot be read
            // is never taken for an image without toolchains.
            None => {
                let dir = self.settings.layout.data_dir().join(images::IMAGES_DIR);
                let id = found.id.clone();
                maint::blocking(move || super::programs::read_programs(&dir, &id))
                    .await
                    .map_err(|e| self.maint_error("what is kept of an image", e))?
                    .map_err(|why| {
                        Error::new(
                            ErrorCode::BackendRuntimeRefused,
                            format!(
                                "{why}. No `[[images]]` entry refers to the image now, so its \
                                 toolchains are not known either. Deploy again so that another \
                                 image is chosen, or name this one in an entry"
                            ),
                        )
                    })?
                    .map(|kept| kept.toolchains.into_iter().map(|t| t.listed).collect())
                    .unwrap_or_default()
            }
        };
        self.look_for_programs(&live, &found, &rust, true)
            .await?
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::BackendRuntimeUnavailable,
                    "the image was not examined for programs",
                )
            })
    }

    /// What was found in the image `id` for programs, by an earlier look: no
    /// container is started. `None`: nothing is known, or what is kept is of
    /// another release's look. A plan takes its facts from here, and never
    /// from what the deployer says of the image.
    pub fn known_programs(&self, id: &str) -> Result<Option<Arc<super::programs::ImagePrograms>>> {
        if let Some(Ok(said)) = lock(&self.undecided_programs).of_id(id, Instant::now()) {
            return Ok(Some(Arc::new(said)));
        }
        let dir = self.settings.layout.data_dir().join(images::IMAGES_DIR);
        let kept = super::programs::read_programs(&dir, id)
            .map_err(|why| Error::new(ErrorCode::BackendRuntimeRefused, why))?;
        Ok(kept.filter(|kept| kept.is_current()).map(Arc::new))
    }

    /// What is kept of the image `found` with the toolchains `rust`, or what
    /// a self-test finds now. `None` when there is nothing kept and `examine`
    /// is false. Only what is decided is kept, and `check` keeps nothing. An
    /// examination that decided nothing is remembered for some minutes
    /// ([`images::Remembered`]); a runtime that could not run it is asked
    /// again at once.
    async fn look_for_programs(
        &self,
        live: &Live,
        found: &api::ImageInspect,
        rust: &[openseat_types::config::Interpreter],
        examine: bool,
    ) -> Result<Option<super::programs::ImagePrograms>> {
        use super::programs;
        let arch = std::env::consts::ARCH;
        let dir = self.settings.layout.data_dir().join(images::IMAGES_DIR);
        let again = self
            .examine_again
            .load(std::sync::atomic::Ordering::Relaxed);
        let kept = {
            let (dir, id) = (dir.clone(), found.id.clone());
            maint::blocking(move || programs::read_programs(&dir, &id))
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
        };
        match kept {
            Ok(Some(kept)) if !again && kept.inputs == programs::inputs(rust, arch) => {
                return Ok(Some(kept));
            }
            Ok(_) => {}
            Err(why) => {
                tracing::warn!(backend = %self.settings.name, "{why}; examined again");
            }
        }
        let inputs = programs::inputs(rust, arch);
        let said = lock(&self.undecided_programs).get(&found.id, &inputs, Instant::now());
        if let Some(said) = said.filter(|_| !again) {
            return said.map(Some).map_err(|(code, why)| Error::new(code, why));
        }
        if !examine {
            return Ok(None);
        }
        let bounds = programs::bounds(rust.len());
        let refused = |why: String| Error::new(ErrorCode::BackendRuntimeRefused, why);
        let undecided = |said: UndecidedPrograms| {
            lock(&self.undecided_programs).put(&found.id, &inputs, Instant::now(), said.clone());
            said.map(Some).map_err(|(code, why)| Error::new(code, why))
        };
        let ended = match self
            .self_test(live)
            .run_raw(
                &found.id,
                image_env(&found.config.env),
                |log_in| {
                    let cargos: Vec<&Path> = rust.iter().map(|i| i.path.as_path()).collect();
                    programs::args(log_in, &cargos, arch)
                },
                bounds,
            )
            .await
        {
            Ok(images::Bounded::Answer(ended)) => ended,
            Ok(images::Bounded::WaitEnded) => {
                return undecided(Err((
                    ErrorCode::BackendRuntimeUnavailable,
                    format!(
                        "the self-test for programs did not end within its wait of {} s",
                        bounds.wait.as_secs()
                    ),
                )));
            }
            Ok(images::Bounded::TooLarge) => {
                return undecided(Err((
                    ErrorCode::BackendRuntimeRefused,
                    format!(
                        "the answer of the self-test for programs is larger than its bound of \
                         {} bytes",
                        bounds.answer_bytes
                    ),
                )));
            }
            Err(Undecided::Unavailable(why)) => {
                return Err(Error::new(ErrorCode::BackendRuntimeUnavailable, why));
            }
            Err(Undecided::Refused(why) | Undecided::Failed(why)) => {
                return Err(refused(format!(
                    "the self-test for programs could not run: {why}"
                )));
            }
        };
        let (id, rust) = (found.id.clone(), rust.to_vec());
        let observe = self.settings.observe;
        let judged = maint::blocking(move || {
            let programs = programs::judge_programs(&ended, &id, &rust, arch)?;
            let written = if observe || !programs.is_decided() {
                Ok(())
            } else {
                programs::write_programs(&dir, &programs)
            };
            Ok::<_, String>((programs, written))
        })
        .await
        .map_err(|e| self.maint_error("the self-test for programs", e))?;
        let (programs, written) = match judged {
            Ok(judged) => judged,
            Err(why) => return undecided(Err((ErrorCode::BackendRuntimeRefused, why))),
        };
        if !programs.is_decided() {
            return undecided(Ok(programs));
        }
        if let Err(e) = written {
            tracing::warn!(
                backend = %self.settings.name,
                "what was found in the image {} for programs cannot be written: {e}",
                programs.id
            );
        }
        Ok(Some(programs))
    }

    /// What a self-test container needs of this backend.
    fn self_test<'a>(&'a self, live: &'a Live) -> images::SelfTest<'a> {
        images::SelfTest {
            client: &live.client,
            info: &live.info,
            service: live.service,
            setup: live.setup,
            trees: &self.host.trees,
            hub_label: &live.hub_label,
            maker: &self.maker,
            runtime_uid: live.runtime.0,
            hub_uid: self.host.hub.0,
            probe_id: live.probe_id,
            book: &self.probes,
        }
    }
}

impl crate::backend::Environments for PodmanBackend {
    /// Refused: a `podman` backend plans on an image ([`Self::plan_on_image`]).
    fn plan(
        &self,
        _plan: &openseat_types::plan::EnvironmentPlan,
        _bundle_dir: &Path,
        _space: SpaceId,
    ) -> Result<EnvironmentSpec> {
        Err(crate::error::unsupported_here(
            "a `podman` backend plans an environment on an image: the deployment chooses one",
        ))
    }

    fn plan_with_steps(
        &self,
        _plan: &openseat_types::plan::EnvironmentPlan,
        _bundle_dir: &Path,
        _space: SpaceId,
        _steps: &[openseat_types::plan::PlanStep],
        _bundle: &str,
    ) -> Result<EnvironmentSpec> {
        Err(crate::error::unsupported_here(
            "a `podman` backend plans an environment on an image: the deployment chooses one",
        ))
    }

    /// The plan inside `image` ([`crate::env::plan_on_image`]): the
    /// image's interpreters, platform and uv. R is refused until the R
    /// image of the tests exists (C108).
    fn plan_on_image(
        &self,
        plan: &openseat_types::plan::EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[openseat_types::plan::PlanStep],
        bundle: &str,
        image: &crate::backend::ImageUse,
    ) -> Result<EnvironmentSpec> {
        // Refused when the deployment is planned, with the cause's code
        // (C138(10)).
        build::plan_refused(plan, steps)?;
        use openseat_types::plan::EnvironmentPlan;
        let mut image = image.clone();
        image.programs = match plan {
            EnvironmentPlan::RustCargo { .. } | EnvironmentPlan::PrebuiltBinary { .. } => {
                self.known_programs(&image.id)?
            }
            _ => None,
        };
        crate::env::plan_on_image(
            &self.settings.layout,
            &self.settings.builds,
            plan,
            bundle_dir,
            space,
            steps,
            bundle,
            &image,
        )
    }

    // What the kind does not build is refused by `refused_on_image`.
    fn able_to_build(
        &self,
        _: &openseat_types::plan::EnvironmentPlan,
    ) -> crate::backend::BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn refused_on_image(
        &self,
        plan: &openseat_types::plan::EnvironmentPlan,
        steps: &[openseat_types::plan::PlanStep],
    ) -> Result<()> {
        build::plan_refused(plan, steps)
    }

    fn platform_changed(&self, key: &str) -> Option<bool> {
        self.env_platform_changed(key)
    }

    fn remove(
        &self,
        key: &str,
        still_unused: Option<crate::backend::ReplaceCheck>,
    ) -> crate::backend::BoxFuture<'_, Result<()>> {
        let key = key.to_owned();
        Box::pin(async move { self.remove_env(&key, still_unused).await })
    }

    fn heal(&self, key: &str) -> crate::backend::BoxFuture<'_, Result<()>> {
        let key = key.to_owned();
        Box::pin(async move { self.heal_key(&key).await })
    }

    fn heal_bare(&self) -> crate::backend::BoxFuture<'_, Vec<(String, Error)>> {
        Box::pin(async move { PodmanBackend::heal_bare(self).await })
    }

    fn resolve(
        &self,
        _request: crate::env::ResolveRequest,
        _log: LogSink,
    ) -> crate::backend::BoxFuture<'_, Result<crate::env::Resolved>> {
        Box::pin(async { Err(crate::backend::cannot_resolve()) })
    }

    fn discard_resolution(
        &self,
        _id: openseat_types::id::BuildId,
    ) -> crate::backend::BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Not known: the trees are the runtime user's, where the Hub cannot
    /// look. A start that fails for it says so ([`Self::lost_environment`]).
    fn environment_missing(
        &self,
        _path: &Path,
    ) -> crate::backend::BoxFuture<'_, std::io::Result<bool>> {
        Box::pin(async { Ok(false) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DL-18: a host goes on after the upgrade with the record it has. The
    /// text is the one of the releases before `volume_gids`, which is not
    /// in it: no probe asks for the range. Mutation caught: the settings as
    /// a whole, whose text has the new key.
    #[test]
    fn the_entry_in_the_records_key_is_as_before_volumes() {
        let mut podman = PodmanConfig {
            accept_version: Some("5.4.0".into()),
            ..PodmanConfig::default()
        };
        let before = "(PodmanConfig { socket: \"/run/openseat-podman/podman.sock\", \
                      runtime_user: \"openseat-runtime\", space_uids: (10000, 60000), \
                      build_uids: (9000, 9999), api_timeout: Duration { millis: 10000 }, \
                      accept_version: Some(\"5.4.0\") }, [])";
        assert_eq!(entry_text(&podman, &[]), before);
        podman.volume_gids = Some([62_000, 62_999]);
        assert_eq!(entry_text(&podman, &[]), before);
    }

    /// The `[[images]]` entry of the tests of what an upgrade must not move.
    fn python_image() -> ImageConfig {
        toml::from_str(
            "name = \"py\"\nreference = \"localhost/py:1\"\n\
             python = [{ version = \"3.12\", path = \"/usr/bin/python3.12\" }]\n\
             tools = { uv = \"/opt/uv\" }\n",
        )
        .unwrap()
    }

    /// A host goes on after the upgrade with what it found: an image entry
    /// has the same text in the key of the probes' record, and its self-test
    /// the same inputs, as in the releases before `[[images]] rust`. Both
    /// texts are those releases' own. Mutation caught: the text derived from
    /// the entry as a whole, which has the new key.
    #[test]
    fn an_entry_without_rust_leaves_the_probes_key_and_the_self_tests_inputs_as_they_were() {
        let image = python_image();
        let text = entry_text(&PodmanConfig::default(), std::slice::from_ref(&image));
        assert!(
            text.ends_with(
                ", [ImageConfig { name: \"py\", reference: \"localhost/py:1\", python: \
                 [Interpreter { version: \"3.12\", path: \"/usr/bin/python3.12\" }], r: [], \
                 tools: {\"uv\": \"/opt/uv\"}, r_platform: None }])"
            ),
            "{text}"
        );
        assert_eq!(
            crate::podman::images::inputs(&image, ("x86_64", "linux")),
            "{\"host\":[\"x86_64\",\"linux\"],\"python\":[{\"path\":\"/usr/bin/python3.12\",\
             \"version\":\"3.12\"}],\"r\":[],\"r_platform\":null,\"selftest\":2,\
             \"tools\":{\"uv\":\"/opt/uv\"}}"
        );
    }

    /// [C149(5), C150(7)] The order in which an image was last chosen
    /// only grows: a start that drew an earlier number and stores it
    /// after a later one does not put the order back. Mutation caught:
    /// the number stored as it comes (a pass that began between the two
    /// then removes the tag of an image a start chose after it).
    #[test]
    fn the_order_of_an_images_choices_only_grows() {
        use std::sync::atomic::Ordering;
        let keep = ImageKeep::default();
        keep.choose(3);
        assert_eq!(keep.chosen.load(Ordering::SeqCst), 3);
        // The start that drew 2 comes after the one that drew 3.
        keep.choose(2);
        assert_eq!(keep.chosen.load(Ordering::SeqCst), 3);
        keep.choose(4);
        assert_eq!(keep.chosen.load(Ordering::SeqCst), 4);
    }

    /// [C137(2), F4 of the second review of 4.3-F] The removal's second
    /// look: an access-control list that is missing, or a path that is
    /// gone, is absence; any other error fails the listing and is never
    /// "not given to the space". Mutation caught: every error skipped.
    #[test]
    fn an_access_list_that_cannot_be_read_fails_the_second_look() {
        let root = tempfile::tempdir().unwrap();
        for name in ["a", "b"] {
            std::fs::create_dir(root.path().join(name)).unwrap();
        }
        let given = rundir::acl(rundir::R | rundir::W | rundir::X, &[(4343, rundir::X)]);
        let with = |errno: rustix::io::Errno| {
            let given = given.clone();
            given_to_read(root.path(), 4343, move |path| {
                if path.ends_with("a") {
                    Err(std::io::Error::from_raw_os_error(errno.raw_os_error()))
                } else {
                    Ok(given.clone())
                }
            })
        };
        assert_eq!(
            with(rustix::io::Errno::NODATA).unwrap(),
            vec!["b".to_owned()]
        );
        assert_eq!(
            with(rustix::io::Errno::NOENT).unwrap(),
            vec!["b".to_owned()]
        );
        for errno in [
            rustix::io::Errno::ACCESS,
            rustix::io::Errno::IO,
            rustix::io::Errno::NOMEM,
        ] {
            assert!(with(errno).is_err(), "{errno:?}");
        }
        // A list that is not one: an error too.
        assert!(given_to_read(root.path(), 4343, |_| Ok(vec![1, 2, 3])).is_err());
    }

    #[test]
    fn the_hubs_paths_become_the_containers() {
        let pairs = vec![
            (
                "/var/lib/openseat/run/i/abc".to_owned(),
                "/run/openseat-ctr/i/abc".to_owned(),
            ),
            ("/var/lib/openseat/run".to_owned(), "/x".to_owned()),
        ];
        assert_eq!(
            translate(&pairs, "/var/lib/openseat/run/i/abc/s"),
            "/run/openseat-ctr/i/abc/s"
        );
        assert_eq!(
            translate(&pairs, "--socket=/var/lib/openseat/run/i/abc"),
            "--socket=/run/openseat-ctr/i/abc"
        );
        // Only a whole component.
        assert_eq!(
            translate(&pairs, "/var/lib/openseat/run/i/abcd"),
            "/x/i/abcd"
        );
        assert_eq!(
            translate(&pairs, "/var/lib/openseat/running"),
            "/var/lib/openseat/running"
        );
        assert_eq!(translate(&pairs, "plain"), "plain");
    }

    #[test]
    fn an_images_path_and_language_are_kept() {
        let env = image_env(&[
            "PATH=/opt/bin:/bin".into(),
            "LANG=C.UTF-8".into(),
            "X=1".into(),
        ]);
        assert_eq!(env.path, "/opt/bin:/bin");
        assert_eq!(env.lang.as_deref(), Some("C.UTF-8"));
        assert!(image_env(&[]).path.contains("/usr/bin"));
    }

    #[test]
    fn tmp_is_a_quarter_of_the_memory_within_bounds() {
        assert_eq!(tmp_bytes(512 << 20), 128 << 20);
        assert_eq!(tmp_bytes(1 << 20), 1 << 20);
        assert_eq!(tmp_bytes(64 << 30), 1 << 30);
    }

    /// [C134(2)] The installation id: made once by the serving Hub (0644,
    /// 32 hexadecimal digits), read again the same, never made by `check`,
    /// and refused when the file holds anything else or is a link.
    #[test]
    fn the_installation_id_is_made_once_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let e = installation_label(dir.path(), false).unwrap_err();
        assert!(e.contains("not there yet"), "{e}");
        assert!(!dir.path().join(INSTALLATION_FILE).exists());
        let label = installation_label(dir.path(), true).unwrap();
        let id = label.strip_prefix("hub-").unwrap();
        assert!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()));
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join(INSTALLATION_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o644);
        assert_eq!(installation_label(dir.path(), true).unwrap(), label);
        assert_eq!(installation_label(dir.path(), false).unwrap(), label);
        // Another spelling of the directory: the same id.
        assert_eq!(
            installation_label(&dir.path().join("."), false).unwrap(),
            label
        );
        std::fs::write(dir.path().join(INSTALLATION_FILE), "not an id\n").unwrap();
        assert!(installation_label(dir.path(), true).is_err());
        // A link in its place is not followed when the file is made.
        let other = tempfile::tempdir().unwrap();
        std::fs::remove_file(dir.path().join(INSTALLATION_FILE)).unwrap();
        std::os::unix::fs::symlink(
            other.path().join("target"),
            dir.path().join(INSTALLATION_FILE),
        )
        .unwrap();
        assert!(installation_label(dir.path(), true).is_err());
        assert!(!other.path().join("target").exists());
    }

    /// [C137(4), F7 of the second review of 4.3-F] The installation id is
    /// written whole: starts in the same moment all read one id, none
    /// meets an empty or partial file, and nothing is left beside it; what
    /// a crash left beside it is not taken for it. Mutation caught: the
    /// file made at its place and written afterwards (a start then reads
    /// it empty).
    #[test]
    fn the_installation_id_is_written_whole() {
        for _ in 0..40 {
            let dir = tempfile::tempdir().unwrap();
            // Left by a crash before the link.
            std::fs::write(dir.path().join(format!(".{INSTALLATION_FILE}.0")), "").unwrap();
            let barrier = std::sync::Barrier::new(8);
            let labels: Vec<std::result::Result<String, String>> = std::thread::scope(|s| {
                let handles: Vec<_> = (0..8)
                    .map(|_| {
                        s.spawn(|| {
                            barrier.wait();
                            installation_label(dir.path(), true)
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            let first = labels[0].clone().unwrap();
            for label in &labels {
                assert_eq!(label.as_ref().unwrap(), &first);
            }
            let names: Vec<String> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(names.len(), 2, "{names:?}");
        }
    }

    /// [F20] What a crash left of probes: their runtime directories and
    /// logs, once older than any probe runs and of no probe under way;
    /// instances' are never taken.
    #[test]
    fn the_leftovers_of_probes_are_found_by_name_and_age() {
        let run = tempfile::tempdir().unwrap();
        let logs = tempfile::tempdir().unwrap();
        let aged = |path: &Path| {
            let then = rustix::fs::Timespec {
                tv_sec: 1_000_000,
                tv_nsec: 0,
            };
            rustix::fs::utimensat(
                rustix::fs::CWD,
                path,
                &rustix::fs::Timestamps {
                    last_access: then,
                    last_modification: then,
                },
                rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
            )
            .unwrap();
        };
        let instance = InstanceId::new().to_string();
        for name in [
            "openseat-probe-old",
            "openseat-peer-old",
            "openseat-probe-held",
            "openseat-probe-new",
            instance.as_str(),
        ] {
            std::fs::create_dir(run.path().join(name)).unwrap();
            std::fs::write(logs.path().join(format!("{name}.log")), "").unwrap();
            if name != "openseat-probe-new" {
                aged(&run.path().join(name));
                aged(&logs.path().join(format!("{name}.log")));
            }
        }
        let held = BTreeSet::from(["openseat-probe-held".to_owned()]);
        let mut found = probe_leftovers(run.path(), logs.path(), &held);
        found.sort();
        assert_eq!(
            found,
            [
                ("openseat-peer-old".to_owned(), true),
                ("openseat-peer-old.log".to_owned(), false),
                ("openseat-probe-old".to_owned(), true),
                ("openseat-probe-old.log".to_owned(), false),
            ]
        );
    }
}
