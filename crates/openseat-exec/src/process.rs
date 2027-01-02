//! The `process` backend: for testing only.
//!
//! Every instance is a plain child process of the Hub, running as the Hub's
//! own user with the Hub's view of the host. Nothing keeps spaces apart or
//! keeps content away from the Hub's database and keys, and the backend
//! says so in what it declares.
//!
//! State is kept in files in the instance's runtime directory, so that a
//! restarted Hub finds the instances an earlier process started:
//!
//! * `meta.json`: the metadata, the process id and the process's start time;
//! * `exit.json`: how it ended, written by the process that started it;
//! * `s`: the socket the instance listens on.

use crate::backend::{
    Backend, BoxStream, Capabilities, Capacity, Check, EnvironmentRef, EnvironmentSpec,
    Established, ExitReason, FileWork, HubSocketPlace, InstanceRef, ListedInstance, ListenMode,
    Location, LogSink, MadeVolume, Output, ProbeResult, RunRef, Status, Storage, VolumeSupport,
    VolumeUse, io_error, unknown_instance,
};
use crate::connect::{self, Owner};
use crate::env::{BuildSettings, EnvBuilder, LocalRunner};
use crate::logs::{self, LogStream};
use crate::probe;
use crate::proc::{Liveness, liveness, read_stat, signal_group};
use crate::runs::{self, OutputLimits};
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::helper_protocol::RUN_STOP_TIME;
use openseat_types::id::{InstanceId, SpaceId, VolumeId};
use openseat_types::paths::{Layout, SOCKET_NAME};
use openseat_types::spec::{
    InstanceMetadata, InstanceSpec, OutputTree, RunEnd, RunFinished, RunSpec, RunStatus,
};
use rustix::process::{Pid, Signal};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod volumes;

/// The first line of everything that shows this backend's state.
pub const TESTING_ONLY_WARNING: &str = "TESTING ONLY: content is not isolated";

/// The log size at which `rotate_logs` rotates.
pub const DEFAULT_MAX_LOG_BYTES: u64 = 16 * 1024 * 1024;
/// How many rotated generations of an instance log `housekeeping` keeps.
pub const LOG_GENERATIONS: u32 = 3;

const META_FILE: &str = "meta.json";
const EXIT_FILE: &str = "exit.json";
const POLL: Duration = Duration::from_millis(20);
/// How often removing a runtime directory is tried again when a file
/// appeared in it meanwhile.
const REMOVE_PASSES: u32 = 10;
/// How long to wait for a process to disappear after `SIGKILL`.
const KILL_WAIT: Duration = Duration::from_secs(5);

/// What the backend records about a started instance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct StateFile {
    metadata: InstanceMetadata,
    pid: i32,
    /// The process's start time in clock ticks since boot, from `/proc`.
    /// A process id alone is not an identity: ids are reused.
    start_time: u64,
}

/// How a process ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ExitFile {
    code: Option<i32>,
    signal: Option<i32>,
}

/// Options of the `process` backend.
#[derive(Clone, Debug, Default)]
pub struct ProcessOptions {
    /// Limit each instance's address space to its memory limit. Off by
    /// default: many runtimes reserve far more address space than they use.
    /// Even when on, `resource_limits` is reported missing, because nothing
    /// limits CPU, the number of processes, or the memory of child
    /// processes taken together.
    pub limit_address_space: bool,
}

/// The testing-only backend.
#[derive(Clone, Debug)]
pub struct ProcessBackend {
    layout: Layout,
    options: ProcessOptions,
    builder: Arc<EnvBuilder>,
    /// The instances this process started and whose exit it has yet to
    /// record. For these, "the process is gone" is not yet "lost".
    recording: Arc<Mutex<HashSet<InstanceId>>>,
    /// The runs this object ended at their time limit. Each answers
    /// `timed_out` at every later look, also when the record of that end
    /// could not be written (C123(5)); `remove_run` forgets it.
    timed_out: Arc<Mutex<HashSet<InstanceId>>>,
    /// The runs this object sent SIGKILL at their time limit that had not
    /// ended when it last looked. A later look that finds the process gone
    /// records the end at the time limit then.
    killing: Arc<Mutex<HashSet<InstanceId>>>,
    output_limits: OutputLimits,
}

impl ProcessBackend {
    pub fn new(layout: Layout, builds: BuildSettings) -> Self {
        Self::with_options(layout, builds, ProcessOptions::default())
    }

    pub fn with_options(layout: Layout, builds: BuildSettings, options: ProcessOptions) -> Self {
        let slots = crate::env::BuildSlots::for_settings(&builds);
        Self::with_slots(layout, builds, options, slots)
    }

    /// As `with_options`, with builds that take their turn from `slots`,
    /// shared with the Hub's other backends.
    pub fn with_slots(
        layout: Layout,
        builds: BuildSettings,
        options: ProcessOptions,
        slots: crate::env::BuildSlots,
    ) -> Self {
        let builder = Arc::new(EnvBuilder::with_slots(
            layout.clone(),
            builds,
            crate::env::Platform::detect(),
            slots,
        ));
        Self {
            layout,
            options,
            builder,
            recording: Arc::new(Mutex::new(HashSet::new())),
            timed_out: Arc::new(Mutex::new(HashSet::new())),
            killing: Arc::new(Mutex::new(HashSet::new())),
            output_limits: OutputLimits::default(),
        }
    }

    /// Sets the largest output a run may publish (`limits.output_size`,
    /// `limits.output_files`).
    #[must_use]
    pub fn with_output_limits(mut self, limits: OutputLimits) -> Self {
        self.output_limits = limits;
        self
    }

    /// The environment builder, for planning a build before `prepare`.
    pub fn env_builder(&self) -> &EnvBuilder {
        &self.builder
    }

    /// Chooses package versions for a package file as a build would run:
    /// as a child process of the Hub (stage 3b).
    pub async fn resolve(
        &self,
        request: &crate::env::ResolveRequest,
        log: LogSink,
    ) -> Result<crate::env::Resolved> {
        log.line(TESTING_ONLY_WARNING);
        self.builder.resolve(request, log, &LocalRunner).await
    }

    /// Removes what a resolution of this id left.
    pub async fn discard_resolution(&self, id: openseat_types::id::BuildId) -> Result<()> {
        self.builder.discard_resolution(id).await
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    /// Rotates every instance log larger than `max_bytes`. The Hub calls
    /// this from its housekeeping. Returns how many files were rotated.
    pub fn rotate_logs(&self, max_bytes: u64, keep: u32) -> Result<usize> {
        let dir = self.layout.instance_logs();
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(io_error("cannot read the instance log directory", &e)),
        };
        let mut rotated = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "log")
                && logs::rotate(&path, max_bytes, keep)
                    .map_err(|e| io_error("cannot rotate an instance log", &e))?
            {
                rotated += 1;
            }
        }
        Ok(rotated)
    }

    fn run_dir(&self, instance: &InstanceRef) -> PathBuf {
        self.layout.instance_run_dir(&instance.instance_id)
    }

    /// The metadata, the status, and whether the process has ended without
    /// its exit being recorded yet.
    fn is_recording(&self, instance: &InstanceId) -> bool {
        lock(&self.recording).contains(instance)
    }

    fn status_in(&self, dir: &Path) -> (Option<InstanceMetadata>, Status, bool) {
        let lost = Status::Exited {
            code: None,
            reason: ExitReason::Lost,
        };
        let Some(state) = read_json::<StateFile>(&dir.join(META_FILE)) else {
            return (None, lost, false);
        };
        let mut unrecorded_exit = false;
        let status = if let Some(exit) = read_json::<ExitFile>(&dir.join(EXIT_FILE)) {
            exit_status(exit)
        } else {
            match liveness(state.pid, state.start_time) {
                // Looked at without following a link (C74).
                Liveness::Alive if connect::open_socket(dir, SOCKET_NAME, Owner::Own).is_ok() => {
                    Status::Running
                }
                Liveness::Alive => Status::Starting,
                Liveness::Zombie => {
                    unrecorded_exit = true;
                    lost
                }
                Liveness::Gone => lost,
            }
        };
        (Some(state.metadata), status, unrecorded_exit)
    }
}

fn lock(set: &Mutex<HashSet<InstanceId>>) -> std::sync::MutexGuard<'_, HashSet<InstanceId>> {
    set.lock().unwrap_or_else(|e| e.into_inner())
}

fn is_lost(status: &Status) -> bool {
    matches!(
        status,
        Status::Exited {
            reason: ExitReason::Lost,
            ..
        }
    )
}

fn exit_status(exit: ExitFile) -> Status {
    Status::Exited {
        code: exit.code,
        reason: match exit.signal {
            Some(signal) => ExitReason::Signalled(signal),
            None => ExitReason::Exited,
        },
    }
}

impl Backend for ProcessBackend {
    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::uniform(
            "process",
            &Established::missing(
                "content runs as the Hub's own user with the Hub's view of the host",
            ),
        );
        let reasons = [
            "an instance can read and write every file the Hub's user can, including the \
             database, the keys and other spaces' files",
            "every instance and every build runs as the Hub's own user",
            "nothing limits CPU, memory or the number of processes; an unprivileged process \
             has no cgroup of its own to give",
            "an instance can open any other instance's socket and can listen anywhere",
            "instances and builds use the host's network; a build is asked to use the proxy \
             and nothing forces it to",
            "instances are children of the Hub and nothing restarts or contains them; they \
             are not relied on to outlive the Hub, although a restarted Hub adopts those \
             that did",
        ];
        for (report, reason) in caps.protections.iter_mut().zip(reasons) {
            report.instances = Established::missing(reason);
            report.builds = Established::missing(reason);
        }
        caps.warning = Some(format!(
            "{TESTING_ONLY_WARNING}. The `process` backend runs publishers' code, including \
             code run while packages are installed, as the Hub's own user. That code can read \
             the Hub's database and keys and every space's secrets and files. Use it only \
             where every publisher is fully trusted and no secret of value is stored."
        ));
        caps.location = Location::Node;
        caps.listen_modes = vec![ListenMode::Unix];
        caps.storage = Storage::Path;
        caps.output = Output::File;
        caps.file_work = FileWork::Backend;
        caps.capacity = Capacity::Host;
        caps.testing_only = true;
        caps
    }

    async fn space_data_empty(&self, space: SpaceId) -> Result<bool> {
        let _ = space;
        Err(crate::error::unsupported("space_data_empty"))
    }

    async fn hand_over_space(&self, space: SpaceId) -> Result<()> {
        let _ = space;
        Err(crate::error::unsupported("hand_over_space"))
    }

    async fn take_space(&self, space: SpaceId) -> Result<PathBuf> {
        let _ = space;
        Err(crate::error::unsupported("take_space"))
    }

    async fn space_data_size(&self, space: SpaceId) -> Result<Option<u64>> {
        let _ = space;
        Err(crate::error::unsupported("space_data_size"))
    }

    async fn room_for_move(&self, bytes: u64) -> Result<()> {
        let _ = bytes;
        Err(crate::error::unsupported("room_for_move"))
    }

    /// As it is: this kind moves no space.
    fn move_refusal(
        &self,
        asked: &str,
        space: SpaceId,
        error: openseat_types::error::Error,
    ) -> openseat_types::error::Error {
        let _ = (asked, space);
        error
    }

    /// Nothing to probe: the declarations as they are.
    async fn establish(&self) -> Result<Capabilities> {
        Ok(Backend::capabilities(self))
    }

    fn kind_version(&self) -> String {
        String::new()
    }

    /// It probes nothing: nothing is kept.
    async fn establish_needed(&self, _last: Option<crate::LastEstablished>) -> bool {
        true
    }

    fn attempts(&self) -> Option<Vec<openseat_types::helper_protocol::ProbeCheck>> {
        None
    }

    /// No images.
    async fn images(&self) -> Result<Vec<crate::backend::FoundImage>> {
        Ok(Vec::new())
    }

    /// No notes of its own: the helper keeps its records.
    async fn unreadable_notes(&self) -> Vec<String> {
        Vec::new()
    }

    /// Rotates the instances' logs.
    async fn housekeeping(&self) -> Result<()> {
        let backend = self.clone();
        tokio::task::spawn_blocking(move || {
            // The gate of `hub.lock` (C89).
            openseat_types::shared::files::gate()
                .map_err(|e| Error::new(ErrorCode::BackendRuntimeUnavailable, e.to_string()))?;
            backend.rotate_logs(DEFAULT_MAX_LOG_BYTES, LOG_GENERATIONS)
        })
        .await
        .map_err(|e| {
            Error::new(
                ErrorCode::InstanceLost,
                format!("rotating instance logs ended early: {e}"),
            )
        })?
        .map(|_| ())
    }

    /// Builds or reuses the environment. The testing line is not written
    /// here: every deployment begins its plan phase with it, whether an
    /// environment is built or reused (C21).
    async fn prepare(&self, spec: EnvironmentSpec, log: LogSink) -> Result<EnvironmentRef> {
        self.builder.prepare(spec, log, &LocalRunner).await
    }

    async fn start(&self, mut spec: InstanceSpec) -> Result<InstanceRef> {
        let instance = InstanceRef::new(spec.instance_id.clone());
        let Some((program, args)) = spec.command.split_first() else {
            return Err(Error::new(
                ErrorCode::InstanceExitedAtStart,
                "the launch command is empty; the content type or the space's `[launch]` \
                 must give one",
            ));
        };
        volumes::give(&self.layout, &spec.volumes, &mut spec.env).await?;
        // The Hub binds the unit's Hub socket before it asks for the unit;
        // a directory without it is refused, as the systemd backend's
        // helper refuses it.
        let hub_dir = self.layout.hub_socket_dir(&spec.instance_id);
        openseat_types::shared::files::call(move || crate::hub_dir::check_before_start(&hub_dir))
            .await
            .map_err(|e| io_error(&format!("cannot start `{instance}`"), &e))?;
        let dir = self.run_dir(&instance);
        // One guarded call that is awaited (stage 5, C128(4)): making
        // the directory holds no thread of the runtime.
        let made = dir.clone();
        openseat_types::shared::files::call(move || make_run_dir(&made))
            .await
            .map_err(|e| {
                io_error(
                    &format!("cannot create the runtime directory of `{instance}`"),
                    &e,
                )
            })?;
        let started = self.spawn(&spec, program, args, &dir);
        if started.is_err() {
            let gone = dir.clone();
            let _ =
                openseat_types::shared::files::long(move || std::fs::remove_dir_all(&gone)).await;
        }
        started.map(|()| instance)
    }

    async fn stop(&self, instance: &InstanceRef, grace: Duration) -> Result<()> {
        self.stop_process(instance, grace).await?;
        Backend::remove_hub_socket_dir(self, &instance.instance_id).await
    }

    async fn list(&self) -> Result<Vec<ListedInstance>> {
        self.list_instances().await
    }
    async fn status(&self, instance: &InstanceRef) -> Result<Status> {
        let dir = self.run_dir(instance);
        if !dir.exists() {
            return Err(unknown_instance(instance));
        }
        let (_, mut status, mut unrecorded) = self.status_in(&dir);
        // Between a child's exit and the record of it there is a moment in
        // which only "ended" is known: the child is a zombie, or it was
        // reaped and its exit is being written. Give the record that moment.
        let deadline = Instant::now() + Duration::from_millis(500);
        while (unrecorded || (self.is_recording(&instance.instance_id) && is_lost(&status)))
            && Instant::now() < deadline
        {
            tokio::time::sleep(POLL).await;
            (_, status, unrecorded) = self.status_in(&dir);
        }
        // The record may have been written between the last look and the
        // end of the wait.
        if is_lost(&status) {
            (_, status, _) = self.status_in(&dir);
        }
        Ok(status)
    }

    async fn probe(&self, instance: &InstanceRef, check: &Check) -> ProbeResult {
        // Content runs as the Hub's user here, so its socket is the Hub's.
        let dir = self.run_dir(instance);
        probe::probe_socket(&dir, SOCKET_NAME, Owner::Own, check).await
    }

    async fn connect(&self, instance: &InstanceRef) -> Result<BoxStream> {
        let dir = self.run_dir(instance);
        if !dir.exists() {
            return Err(unknown_instance(instance));
        }
        connect::connect(&dir, SOCKET_NAME, Owner::Own)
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
        let path = logs::instance_log(&self.layout, &instance.instance_id);
        // The log outlives the instance, so that one can read why it ended.
        if !path.exists() && !self.run_dir(instance).exists() {
            return Err(unknown_instance(instance));
        }
        Ok(logs::read(path, from_offset, follow))
    }

    async fn prepare_space(&self, space: SpaceId) -> Result<PathBuf> {
        let path = self.layout.space_data(space);
        std::fs::create_dir_all(&path)
            .map_err(|e| io_error("cannot create the space's data directory", &e))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| io_error("cannot set the mode of the space's data directory", &e))?;
        Ok(path)
    }

    async fn remove_space(&self, space: SpaceId) -> Result<()> {
        let data = self.layout.space_data(space);
        let Some(dir) = data.parent() else {
            return Ok(());
        };
        match std::fs::remove_dir_all(dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_error("cannot remove the space's data directory", &e)),
        }
    }

    async fn start_run(&self, mut spec: RunSpec) -> Result<RunRef> {
        let run = RunRef {
            run_id: spec.run_id,
            instance_id: spec.instance_id.clone(),
        };
        let Some((program, args)) = spec.command.split_first() else {
            return Err(Error::new(ErrorCode::RunFailed, "the run command is empty"));
        };
        volumes::give(&self.layout, &spec.volumes, &mut spec.env).await?;
        let dir = self.layout.run_run_dir(&spec.instance_id);
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| io_error("cannot create the runtime directory", &e))?;
        }
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|e| io_error("cannot create the run's runtime directory", &e))?;
        // The record that this backend was asked to start the run comes
        // before anything is started (C128(6)). It is in the runtime
        // directory, so it does not outlive a restart of the host.
        if let Err(e) = std::fs::write(dir.join(RUN_ASKED_FILE), b"") {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(io_error("cannot record the run's start", &e));
        }
        let started = runs::prepare_scratch_blocking(&self.layout, &spec)
            .await
            .map_err(|e| io_error("cannot make the run's directories", &e))
            .and_then(|()| self.spawn_run(&spec, program, args, &dir));
        if started.is_err() {
            let _ = std::fs::remove_dir_all(&dir);
            let _ = runs::remove_scratch(&self.layout, spec.run_id);
        }
        started.map(|()| run)
    }

    async fn volume_support(&self) -> VolumeSupport {
        VolumeSupport {
            volumes: true,
            hard_quota: false,
            reason: Some(format!(
                "{}, and it does not enforce a mount that is read-only",
                volumes::NO_HARD_QUOTA
            )),
        }
    }

    async fn create_volume(
        &self,
        id: VolumeId,
        _quota: u64,
        hard: bool,
        _group: Option<u32>,
    ) -> Result<MadeVolume> {
        volumes::create(&self.layout, id, hard).await
    }

    async fn resize_volume(&self, _id: VolumeId, _quota: u64, hard: bool) -> Result<()> {
        volumes::only_measured(hard)
    }

    async fn measure_volume(&self, id: VolumeId) -> Result<VolumeUse> {
        volumes::measure(&self.layout, id).await
    }

    async fn remove_volume(&self, id: VolumeId) -> Result<bool> {
        volumes::remove(&self.layout, id).await
    }

    async fn hub_socket_dir(
        &self,
        _space: SpaceId,
        instance: &InstanceId,
    ) -> Result<HubSocketPlace> {
        // Every process runs as the Hub's own user here.
        let dir = crate::hub_dir::make(&self.layout.hub_socket_root(), instance.as_str())
            .map_err(|e| io_error("cannot create the unit's Hub socket directory", &e))?;
        Ok(HubSocketPlace::local(dir, crate::hub_dir::own_uid()))
    }

    async fn remove_hub_socket_dir(&self, instance: &InstanceId) -> Result<()> {
        crate::hub_dir::remove(&self.layout.hub_socket_root(), instance.as_str())
            .map_err(|e| io_error("cannot remove the unit's Hub socket directory", &e))
    }

    async fn hub_socket_dirs(&self) -> Result<Vec<InstanceId>> {
        Ok(crate::hub_dir::list(&self.layout.hub_socket_root())
            .map_err(|e| io_error("cannot read the Hub socket directories", &e))?
            .into_iter()
            .filter_map(|name| name.parse().ok())
            .collect())
    }

    async fn run_status(&self, run: &RunRef) -> Result<RunStatus> {
        let timed_out = RunStatus::Ended {
            end: RunEnd::TimedOut,
            exit_code: None,
        };
        if lock(&self.timed_out).contains(&run.instance_id) {
            return Ok(timed_out);
        }
        let dir = self.layout.run_run_dir(&run.instance_id);
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            if let Some(result) = read_json::<RunResultFile>(&dir.join(RUN_RESULT_FILE)) {
                return Ok(RunStatus::Ended {
                    end: result.end,
                    exit_code: result.exit_code,
                });
            }
            let Some(state) = read_json::<RunStateFile>(&dir.join(RUN_STATE_FILE)) else {
                return Ok(RunStatus::Lost);
            };
            match liveness(state.pid, state.start_time) {
                Liveness::Alive => {
                    // A run whose Hub went away has nobody to end it at
                    // its time limit. This backend is for testing only;
                    // the limit is applied when the run is next looked at.
                    if !self.is_recording(&run.instance_id) && now_ms() > state.deadline_ms {
                        // A process that outlived SIGKILL still runs: no
                        // end is recorded for it, and the error says so.
                        // A later look that finds it gone records the end.
                        lock(&self.killing).insert(run.instance_id.clone());
                        end_process(state.pid, state.start_time, Duration::ZERO).await?;
                        return Ok(self.ended_at_limit(run, &dir));
                    }
                    return Ok(RunStatus::Running);
                }
                // Ended after this object sent it SIGKILL at its limit.
                _ if lock(&self.killing).contains(&run.instance_id) => {
                    return Ok(self.ended_at_limit(run, &dir));
                }
                // Ended, and the record of it is being written: by this
                // object, or by whatever outlived the object that started
                // the run.
                _ if Instant::now() < deadline => {
                    tokio::time::sleep(POLL).await;
                }
                _ => return Ok(RunStatus::Lost),
            }
        }
    }

    /// The record of the start is written before the program is started,
    /// the state file once its process was made, and the result file
    /// only after that. All three are in the run's runtime directory: a
    /// restart of the host removes them, and the run then reads as one
    /// with no record of its start. This backend is for testing only.
    async fn run_was_started(&self, run: &RunRef) -> Option<bool> {
        let dir = self.layout.run_run_dir(&run.instance_id);
        let mut known = false;
        for name in [RUN_ASKED_FILE, RUN_STATE_FILE, RUN_RESULT_FILE] {
            match std::fs::symlink_metadata(dir.join(name)) {
                Ok(_) => known = true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
        Some(known)
    }

    /// It checks nothing after a start.
    fn runtime_refusal(&self) -> Option<String> {
        None
    }

    async fn retry_runtime(&self) -> Result<()> {
        Ok(())
    }

    fn runtime_test(&self) -> bool {
        false
    }

    fn start_record_lasts(&self) -> bool {
        false
    }

    async fn stop_run(&self, run: &RunRef, grace: Duration) -> Result<()> {
        let dir = self.layout.run_run_dir(&run.instance_id);
        if let Some(state) = read_json::<RunStateFile>(&dir.join(RUN_STATE_FILE))
            && read_json::<RunResultFile>(&dir.join(RUN_RESULT_FILE)).is_none()
        {
            end_process(state.pid, state.start_time, grace).await?;
        }
        Ok(())
    }

    async fn finish_run(&self, run: &RunRef, keep_output: bool) -> Result<RunFinished> {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut status = Backend::run_status(self, run).await?;
        while status == RunStatus::Running {
            if Instant::now() >= deadline {
                return Err(Error::new(
                    ErrorCode::RunLost,
                    format!("run `{run}` is still running; a run is finished after it ended"),
                ));
            }
            tokio::time::sleep(POLL).await;
            status = Backend::run_status(self, run).await?;
        }
        let _ = runs::remove_tree(&self.layout.run_work(run.run_id));
        let output = self.layout.run_output(run.run_id);
        let succeeded = matches!(
            status,
            RunStatus::Ended {
                end: RunEnd::Success,
                ..
            }
        );
        let output = if !output.exists() {
            OutputTree::None
        } else if keep_output && succeeded {
            runs::check_output(&output, self.output_limits)
        } else {
            let _ = runs::remove_tree(&output);
            OutputTree::None
        };
        Ok(RunFinished { status, output })
    }

    async fn remove_run(&self, run: &RunRef) -> Result<()> {
        if Backend::run_status(self, run).await? == RunStatus::Running {
            return Err(Error::new(
                ErrorCode::RunLost,
                format!("run `{run}` is still running; stop it first"),
            ));
        }
        runs::remove_scratch(&self.layout, run.run_id)
            .map_err(|e| io_error("cannot remove the run's directory", &e))?;
        Backend::remove_hub_socket_dir(self, &run.instance_id).await?;
        match std::fs::remove_dir_all(self.layout.run_run_dir(&run.instance_id)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(io_error("cannot remove the run's runtime directory", &e))
            }
            _ => {
                lock(&self.timed_out).remove(&run.instance_id);
                lock(&self.killing).remove(&run.instance_id);
                Ok(())
            }
        }
    }
}

impl ProcessBackend {
    /// A run this object ended at its time limit, whose process is gone.
    /// The mark keeps the answer for this object's later looks, also when
    /// the record cannot be written; the record keeps it for others.
    fn ended_at_limit(&self, run: &RunRef, dir: &Path) -> RunStatus {
        lock(&self.timed_out).insert(run.instance_id.clone());
        lock(&self.killing).remove(&run.instance_id);
        let result = RunResultFile {
            end: RunEnd::TimedOut,
            exit_code: None,
        };
        let _ = write_json(&dir.join(RUN_RESULT_FILE), &result);
        RunStatus::Ended {
            end: result.end,
            exit_code: result.exit_code,
        }
    }

    async fn stop_process(&self, instance: &InstanceRef, grace: Duration) -> Result<()> {
        let dir = self.run_dir(instance);
        if !dir.exists() {
            return Ok(());
        }
        if let Some(state) = read_json::<StateFile>(&dir.join(META_FILE)) {
            end_process(state.pid, state.start_time, grace).await?;
        }
        // The task that records how the process ended may write its file
        // while the directory is being emptied; another pass removes it.
        let mut passes = 0;
        loop {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e)
                    if e.kind() == std::io::ErrorKind::DirectoryNotEmpty
                        && passes < REMOVE_PASSES =>
                {
                    passes += 1;
                    tokio::time::sleep(POLL).await;
                }
                Err(e) => return Err(io_error("cannot remove the runtime directory", &e)),
            }
        }
    }

    async fn list_instances(&self) -> Result<Vec<ListedInstance>> {
        let root = self
            .layout
            .instance_run_dir(&InstanceId::new())
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let entries = match std::fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(io_error("cannot read the runtime directory", &e)),
        };
        let mut listed = Vec::new();
        for entry in entries.flatten() {
            // Anything that is not named like an instance is not ours.
            let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<InstanceId>().ok())
            else {
                continue;
            };
            let (metadata, status, _) = self.status_in(&entry.path());
            // Metadata that names another instance is not to be believed.
            let metadata = metadata.filter(|m| m.instance_id == id);
            listed.push(ListedInstance {
                instance: InstanceRef::new(id),
                metadata,
                status,
            });
        }
        listed.sort_by(|a, b| a.instance.instance_id.cmp(&b.instance.instance_id));
        Ok(listed)
    }
}

const RUN_STATE_FILE: &str = "run.json";
const RUN_RESULT_FILE: &str = "result.json";
/// Written, empty, before the run's program is started.
const RUN_ASKED_FILE: &str = "asked";

/// What is kept about a run that was started.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct RunStateFile {
    pid: i32,
    start_time: u64,
    /// When the run's time is up: milliseconds since the Unix epoch.
    deadline_ms: u64,
}

/// How a run ended, written by the process that started it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct RunResultFile {
    end: RunEnd,
    exit_code: Option<i32>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl ProcessBackend {
    fn spawn_run(&self, spec: &RunSpec, program: &str, args: &[String], dir: &Path) -> Result<()> {
        let log_path = runs::run_log(&self.layout, spec.run_id);
        let open_log = || {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
                .map_err(|e| io_error("cannot open the run's log file", &e))
        };
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            .env_clear()
            .envs(&spec.env)
            .current_dir(&spec.workdir)
            .stdin(Stdio::null())
            .stdout(open_log()?)
            .stderr(open_log()?)
            .process_group(0)
            .kill_on_drop(false);
        let mut child = command.spawn().map_err(|e| {
            Error::new(
                ErrorCode::RunFailed,
                format!(
                    "cannot run `{program}` in `{}`: {e}",
                    spec.workdir.display()
                ),
            )
        })?;
        let pid = child.id().and_then(|pid| i32::try_from(pid).ok());
        let identity = pid.and_then(|pid| read_stat(pid).map(|stat| (pid, stat.start_time)));
        let Some((pid, start_time)) = identity else {
            let _ = child.start_kill();
            return Err(Error::new(
                ErrorCode::RunLost,
                "cannot read the new process's start time from /proc",
            ));
        };
        let timeout = spec.timeout.as_std();
        let state = RunStateFile {
            pid,
            start_time,
            deadline_ms: now_ms().saturating_add(spec.timeout.as_millis()),
        };
        if let Err(e) = write_json(&dir.join(RUN_STATE_FILE), &state) {
            signal_group(pid, Signal::KILL);
            return Err(io_error("cannot write the run's state file", &e));
        }
        if self.options.limit_address_space {
            limit_address_space(pid, spec.limits.memory.as_bytes());
        }
        let result_path = dir.join(RUN_RESULT_FILE);
        let state_path = dir.join(RUN_STATE_FILE);
        let recording = Arc::clone(&self.recording);
        let id = spec.instance_id.clone();
        lock(&recording).insert(id.clone());
        tokio::spawn(async move {
            use std::os::unix::process::ExitStatusExt;
            let result = match tokio::time::timeout(timeout, child.wait()).await {
                Ok(Ok(status)) => Some(RunResultFile {
                    end: if status.code() == Some(0) {
                        RunEnd::Success
                    } else {
                        RunEnd::Failed
                    },
                    exit_code: status.code().filter(|_| status.signal().is_none()),
                }),
                Ok(Err(_)) => None,
                Err(_) => {
                    // The time limit: the whole group is asked to end, and
                    // ended by force after the stop time of a run's unit.
                    signal_group(pid, Signal::TERM);
                    let _ = tokio::time::timeout(RUN_STOP_TIME, child.wait()).await;
                    signal_group(pid, Signal::KILL);
                    let _ = child.wait().await;
                    Some(RunResultFile {
                        end: RunEnd::TimedOut,
                        exit_code: None,
                    })
                }
            };
            // What the run left running in its group ends with it, as the
            // processes of a unit do.
            signal_group(pid, Signal::KILL);
            if let Some(result) = result
                && read_json::<RunStateFile>(&state_path).is_some_and(|s| s == state)
                && read_json::<RunResultFile>(&result_path).is_none()
            {
                let _ = write_json(&result_path, &result);
            }
            lock(&recording).remove(&id);
        });
        Ok(())
    }
}

impl ProcessBackend {
    fn spawn(&self, spec: &InstanceSpec, program: &str, args: &[String], dir: &Path) -> Result<()> {
        let log_path = logs::instance_log(&self.layout, &spec.instance_id);
        if let Some(parent) = log_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| io_error("cannot create the log directory", &e))?;
        }
        let open_log = || {
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
                .map_err(|e| io_error("cannot open the instance's log file", &e))
        };
        let mut command = tokio::process::Command::new(program);
        command
            .args(args)
            // Only what the spec gives. Nothing of the Hub's own environment,
            // which holds the Hub's secrets, reaches an instance.
            .env_clear()
            .envs(&spec.env)
            .current_dir(&spec.workdir)
            .stdin(Stdio::null())
            // Files, not pipes: the instance must not depend on the Hub
            // reading its output.
            .stdout(open_log()?)
            .stderr(open_log()?)
            // Its own process group, so that stopping reaches its children
            // and a signal sent to the Hub's group does not reach it.
            .process_group(0)
            .kill_on_drop(false);
        let mut child = command.spawn().map_err(|e| {
            Error::new(
                ErrorCode::InstanceExitedAtStart,
                format!(
                    "cannot run `{program}` in `{}`: {e}. Check the launch command and that \
                     the environment was built",
                    spec.workdir.display()
                ),
            )
        })?;
        let pid = child.id().and_then(|pid| i32::try_from(pid).ok());
        // The child is not reaped yet, so its entry in /proc exists even if
        // it has ended already.
        let identity = pid.and_then(|pid| read_stat(pid).map(|stat| (pid, stat.start_time)));
        let Some((pid, start_time)) = identity else {
            let _ = child.start_kill();
            return Err(Error::new(
                ErrorCode::InstanceLost,
                "cannot read the new process's start time from /proc; the `process` backend \
                 needs /proc mounted",
            ));
        };
        let state = StateFile {
            metadata: spec.metadata.clone(),
            pid,
            start_time,
        };
        if let Err(e) = write_json(&dir.join(META_FILE), &state) {
            signal_group(pid, Signal::KILL);
            return Err(io_error("cannot write the instance's metadata file", &e));
        }
        if self.options.limit_address_space {
            limit_address_space(pid, spec.limits.memory.as_bytes());
        }
        let exit_path = dir.join(EXIT_FILE);
        let meta_path = dir.join(META_FILE);
        let recording = Arc::clone(&self.recording);
        let id = spec.instance_id.clone();
        lock(&recording).insert(id.clone());
        tokio::spawn(async move {
            if let Ok(status) = child.wait().await {
                use std::os::unix::process::ExitStatusExt;
                let exit = ExitFile {
                    code: status.code(),
                    signal: status.signal(),
                };
                // Only while the directory is still this instance's: `stop`
                // may have removed it, and the id is never used twice.
                if read_json::<StateFile>(&meta_path).is_some_and(|s| s == state) {
                    let _ = write_json(&exit_path, &exit);
                }
            }
            lock(&recording).remove(&id);
        });
        Ok(())
    }
}

/// Ends the process group led by `pid`: `SIGTERM`, and `SIGKILL` once
/// `grace` has passed. Does nothing when the process with that start time
/// no longer exists, so a reused process id is never signalled.
async fn end_process(pid: i32, start_time: u64, grace: Duration) -> Result<()> {
    if liveness(pid, start_time) == Liveness::Alive {
        signal_group(pid, Signal::TERM);
        if !wait_gone(pid, start_time, grace).await {
            signal_group(pid, Signal::KILL);
            if !wait_gone(pid, start_time, KILL_WAIT).await {
                return Err(Error::new(
                    ErrorCode::InstanceLost,
                    format!("process {pid} did not end after SIGKILL; look at it on the host"),
                ));
            }
            return Ok(());
        }
    }
    // The leader is gone; processes it left behind in its group are not
    // wanted either. If the id now belongs to an unrelated process, leave
    // that one alone.
    if read_stat(pid).is_none_or(|stat| stat.start_time == start_time) {
        signal_group(pid, Signal::KILL);
    }
    Ok(())
}

async fn wait_gone(pid: i32, start_time: u64, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if liveness(pid, start_time) != Liveness::Alive {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(POLL).await;
    }
}

fn limit_address_space(pid: i32, bytes: u64) {
    use rustix::process::{Resource, Rlimit, prlimit};
    let limit = Rlimit {
        current: Some(bytes),
        maximum: Some(bytes),
    };
    // Best effort: the protection is reported missing either way.
    if pid > 1 {
        let _ = prlimit(Pid::from_raw(pid), Resource::As, limit);
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    // A link here would let whoever made it choose what the Hub believes.
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return None;
    }
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Writes a file so that a reader sees the old content or the new, never a
/// part of it.
fn write_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&serde_json::to_vec(value).map_err(std::io::Error::other)?)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)
}

impl ProcessBackend {
    /// [`crate::env::EnvBuilder::heal`] with this kind's runner.
    pub async fn heal_environment(&self, key: &str) -> Result<()> {
        self.builder.heal(key, &LocalRunner).await
    }

    /// [`crate::env::EnvBuilder::remove`] with this kind's runner, which
    /// puts right first what a build that was cut off left.
    pub async fn remove_environment(
        &self,
        key: &str,
        still_unused: Option<crate::backend::ReplaceCheck>,
    ) -> Result<()> {
        self.builder.remove(key, still_unused, &LocalRunner).await
    }

    /// [`crate::env::EnvBuilder::heal_bare`] with this kind's runner.
    pub async fn heal_bare_environments(&self) -> Vec<(String, openseat_types::error::Error)> {
        self.builder.heal_bare(&LocalRunner).await
    }
}

crate::backend::environments_of_backend!(ProcessBackend, {
    fn able_to_build(
        &self,
        _: &openseat_types::plan::EnvironmentPlan,
    ) -> crate::backend::BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }
});

/// Makes the runtime directory of an instance, and the directory that
/// holds it. Creating the directory is also the check that the id is
/// unused. Blocking: in a guarded call.
fn make_run_dir(dir: &Path) -> std::io::Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::DirBuilder::new().mode(0o700).create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Protection;

    /// [C128(4)] The start of an instance makes its runtime directory
    /// in a guarded call that is awaited, not in the task's thread.
    #[test]
    fn the_start_makes_the_runtime_directory_in_an_awaited_call() {
        let source = include_str!("process.rs");
        let from = source.find("\n    async fn start(").unwrap();
        let body = &source[from..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        assert!(body.contains("files::call(move || make_run_dir("), "{body}");
        for direct in ["create_dir_all(", "DirBuilder", "let _ = std::fs::"] {
            assert!(!body.contains(direct), "in the task's thread: {direct}");
        }
    }

    #[test]
    fn every_protection_is_declared_missing_and_the_warning_is_plain() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("d"), dir.path().join("r"));
        let caps = ProcessBackend::new(layout, BuildSettings::default()).capabilities();
        assert_eq!(caps.protections.len(), 6);
        for protection in Protection::ALL {
            assert!(!caps.has(protection), "{protection}");
            assert!(!caps.has_for_builds(protection), "{protection}");
            let report = caps.report(protection).unwrap();
            assert!(
                matches!(&report.instances, Established::Missing { reason } if !reason.is_empty())
            );
        }
        assert!(
            caps.warning
                .as_deref()
                .unwrap()
                .starts_with(TESTING_ONLY_WARNING)
        );
        assert!(caps.require(&[]).is_ok(), "it requires nothing by default");
        let err = caps_err(dir.path());
        assert_eq!(err.code, ErrorCode::IsolationProtectionMissing);
    }

    #[tokio::test]
    async fn it_declares_a_testing_backend_of_this_host_and_rotates_logs_in_housekeeping() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("d"), dir.path().join("r"));
        let backend = ProcessBackend::new(layout.clone(), BuildSettings::default());
        let caps = Backend::capabilities(&backend);
        assert!(caps.testing_only);
        assert!(
            caps.unprotected(),
            "every protection is established missing"
        );
        assert_eq!(caps.location, Location::Node);
        assert_eq!(caps.listen_modes, [ListenMode::Unix]);
        assert_eq!(caps.storage, Storage::Path);
        assert_eq!(caps.output, Output::File);
        assert_eq!(caps.file_work, FileWork::Backend);
        assert_eq!(caps.capacity, Capacity::Host);
        assert!(
            crate::kinds::check_declarations(openseat_types::config::BackendKind::Process, &caps)
                .is_ok()
        );
        assert_eq!(Backend::establish(&backend).await.unwrap(), caps);
        assert_eq!(Backend::kind_version(&backend), "");

        // A log over the limit is rotated; a sparse file is enough.
        let logs = layout.instance_logs();
        std::fs::create_dir_all(&logs).unwrap();
        let log = logs.join("x.log");
        std::fs::File::create(&log)
            .unwrap()
            .set_len(DEFAULT_MAX_LOG_BYTES + 1)
            .unwrap();
        Backend::housekeeping(&backend).await.unwrap();
        assert!(crate::logs::rotated(&log, 1).exists());
        assert!(std::fs::metadata(&log).map_or(0, |m| m.len()) <= DEFAULT_MAX_LOG_BYTES);
    }

    #[tokio::test]
    async fn the_process_kind_moves_no_space() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("d"), dir.path().join("r"));
        let backend = ProcessBackend::new(layout, BuildSettings::default());
        let moves =
            crate::conformance::lifecycle::moves_a_space_or_refuses(&backend, SpaceId::new()).await;
        assert!(!moves);
    }

    fn caps_err(dir: &Path) -> Error {
        let layout = Layout::new(dir.join("d"), dir.join("r"));
        ProcessBackend::new(layout, BuildSettings::default())
            .capabilities()
            .require(&[Protection::FsIsolation])
            .unwrap_err()
    }

    #[test]
    fn a_state_file_that_is_a_link_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.json");
        write_json(
            &real,
            &ExitFile {
                code: Some(0),
                signal: None,
            },
        )
        .unwrap();
        assert!(read_json::<ExitFile>(&real).is_some());
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(read_json::<ExitFile>(&link).is_none());
        std::fs::write(&real, b"{ not json").unwrap();
        assert!(read_json::<ExitFile>(&real).is_none());
    }
}
