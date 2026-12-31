//! A fake remote kind: `process` behind a relay, for the tests of what a
//! remote kind needs of the Hub (stage 6, piece 6.0-A).
//!
//! The instances are plain processes of the Hub's user, so that the neutral
//! conformance suite can run on it, but everything a remote kind changes is
//! as a remote kind has it:
//!
//! *   the declarations are `location = remote`, `listen = tcp`,
//!     `storage = volume`, `capacity = own` and `file_work = workload`
//!     (C23), and the kind's name is [`KIND`];
//! *   `connect` gives a stream that is no socket: the far end of an
//!     in-memory pipe whose near end is pumped to the instance's socket
//!     (C21);
//! *   the Hub socket place is [`HubSocketPlace::Relayed`]: no directory is
//!     made and the Hub binds nothing (C22); `hub_socket_dirs` lists the
//!     instances whose relay was registered.
//!
//! It is a test double, never built from the configuration.

use crate::backend::{
    Backend, BoxFuture, BoxStream, Capabilities, Capacity, Check, EnvironmentRef, EnvironmentSpec,
    Environments, FileWork, FoundImage, HubSocketPlace, ImageUse, InstanceRef, LastEstablished,
    ListedInstance, ListenMode, Location, LogSink, ProbeResult, ReplaceCheck, RunRef, Status,
    Storage, boxed,
};
use crate::env::{BuildSettings, ResolveRequest, Resolved};
use crate::logs::LogStream;
use crate::process::ProcessBackend;
use openseat_types::error::{Error, Result};
use openseat_types::helper_protocol::ProbeCheck;
use openseat_types::id::{BuildId, InstanceId, SpaceId};
use openseat_types::paths::Layout;
use openseat_types::plan::{EnvironmentPlan, PlanStep};
use openseat_types::spec::{InstanceSpec, RunFinished, RunSpec, RunStatus};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The fake kind's name in its declarations.
pub const KIND: &str = "fake-remote";

/// The size of the pipe between the relay's two ends.
const PIPE: usize = 64 * 1024;

/// The fake remote kind.
#[derive(Debug)]
pub struct FakeRemoteBackend {
    inner: ProcessBackend,
    relays: Arc<Mutex<BTreeSet<InstanceId>>>,
    /// How often `hub_socket_dirs` was asked.
    dirs_listed: std::sync::atomic::AtomicUsize,
}

impl FakeRemoteBackend {
    pub fn new(layout: Layout, builds: BuildSettings) -> Self {
        Self {
            inner: ProcessBackend::new(layout, builds),
            relays: Arc::default(),
            dirs_listed: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// How often the units with a relayed place were listed.
    pub fn dirs_listed(&self) -> usize {
        self.dirs_listed.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn relays(&self) -> std::sync::MutexGuard<'_, BTreeSet<InstanceId>> {
        self.relays.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Backend for FakeRemoteBackend {
    fn capabilities(&self) -> Capabilities {
        let mut caps = self.inner.capabilities();
        KIND.clone_into(&mut caps.kind);
        caps.location = Location::Remote;
        caps.listen_modes = vec![ListenMode::Tcp];
        caps.storage = Storage::Volume;
        caps.capacity = Capacity::Own;
        caps.file_work = FileWork::Workload;
        // No agent here holds a deadline (the kind's agent does from
        // piece 6.3-B): the stand-in arms none.
        caps.moving_deadline = false;
        caps
    }
    async fn prepare(&self, spec: EnvironmentSpec, log: LogSink) -> Result<EnvironmentRef> {
        self.inner.prepare(spec, log).await
    }
    async fn start(&self, spec: InstanceSpec) -> Result<InstanceRef> {
        // The kind it wraps would mount them.
        crate::error::refuse_volumes(&spec.volumes, KIND)?;
        self.inner.start(spec).await
    }
    async fn stop(&self, instance: &InstanceRef, grace: Duration) -> Result<()> {
        self.inner.stop(instance, grace).await
    }
    async fn list(&self) -> Result<Vec<ListedInstance>> {
        self.inner.list().await
    }
    async fn status(&self, instance: &InstanceRef) -> Result<Status> {
        self.inner.status(instance).await
    }
    async fn probe(&self, instance: &InstanceRef, check: &Check) -> ProbeResult {
        self.inner.probe(instance, check).await
    }
    async fn connect(&self, instance: &InstanceRef) -> Result<BoxStream> {
        let mut near = self.inner.connect(instance).await?;
        let (far, mut relay) = tokio::io::duplex(PIPE);
        // The relay: what the agent of a real kind does.
        tokio::spawn(async move {
            let _ = tokio::io::copy_bidirectional(&mut near, &mut relay).await;
        });
        Ok(boxed(far))
    }
    async fn logs(&self, instance: &InstanceRef, from: u64, follow: bool) -> Result<LogStream> {
        self.inner.logs(instance, from, follow).await
    }
    async fn prepare_space(&self, space: SpaceId) -> Result<PathBuf> {
        self.inner.prepare_space(space).await
    }
    async fn remove_space(&self, space: SpaceId) -> Result<()> {
        self.inner.remove_space(space).await
    }
    async fn start_run(&self, spec: RunSpec) -> Result<RunRef> {
        crate::error::refuse_volumes(&spec.volumes, KIND)?;
        self.inner.start_run(spec).await
    }
    async fn run_status(&self, run: &RunRef) -> Result<RunStatus> {
        self.inner.run_status(run).await
    }
    async fn run_was_started(&self, run: &RunRef) -> Option<bool> {
        self.inner.run_was_started(run).await
    }
    fn start_record_lasts(&self) -> bool {
        self.inner.start_record_lasts()
    }
    fn runtime_refusal(&self) -> Option<String> {
        self.inner.runtime_refusal()
    }
    async fn retry_runtime(&self) -> Result<()> {
        self.inner.retry_runtime().await
    }
    fn runtime_test(&self) -> bool {
        self.inner.runtime_test()
    }
    async fn stop_run(&self, run: &RunRef, grace: Duration) -> Result<()> {
        self.inner.stop_run(run, grace).await
    }
    async fn finish_run(&self, run: &RunRef, keep_output: bool) -> Result<RunFinished> {
        self.inner.finish_run(run, keep_output).await
    }
    async fn remove_run(&self, run: &RunRef) -> Result<()> {
        self.relays().remove(&run.instance_id);
        self.inner.remove_run(run).await
    }
    async fn hub_socket_dir(
        &self,
        _space: SpaceId,
        instance: &InstanceId,
    ) -> Result<HubSocketPlace> {
        self.relays().insert(instance.clone());
        Ok(HubSocketPlace::Relayed)
    }
    async fn remove_hub_socket_dir(&self, instance: &InstanceId) -> Result<()> {
        self.relays().remove(instance);
        Ok(())
    }
    async fn hub_socket_dirs(&self) -> Result<Vec<InstanceId>> {
        self.dirs_listed
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(self.relays().iter().cloned().collect())
    }
    async fn space_data_empty(&self, space: SpaceId) -> Result<bool> {
        self.inner.space_data_empty(space).await
    }
    async fn hand_over_space(&self, space: SpaceId) -> Result<()> {
        self.inner.hand_over_space(space).await
    }
    async fn take_space(&self, space: SpaceId) -> Result<PathBuf> {
        self.inner.take_space(space).await
    }
    async fn space_data_size(&self, space: SpaceId) -> Result<Option<u64>> {
        self.inner.space_data_size(space).await
    }
    async fn room_for_move(&self, bytes: u64) -> Result<()> {
        self.inner.room_for_move(bytes).await
    }
    fn move_refusal(&self, asked: &str, space: SpaceId, error: Error) -> Error {
        self.inner.move_refusal(asked, space, error)
    }
    async fn establish(&self) -> Result<Capabilities> {
        Ok(self.capabilities())
    }
    async fn housekeeping(&self) -> Result<()> {
        self.inner.housekeeping().await
    }
    fn kind_version(&self) -> String {
        format!("{KIND} {}", self.inner.kind_version())
    }
    async fn establish_needed(&self, last: Option<LastEstablished>) -> bool {
        self.inner.establish_needed(last).await
    }
    fn attempts(&self) -> Option<Vec<ProbeCheck>> {
        self.inner.attempts()
    }
    async fn images(&self) -> Result<Vec<FoundImage>> {
        self.inner.images().await
    }
    async fn unreadable_notes(&self) -> Vec<String> {
        self.inner.unreadable_notes().await
    }
}

impl Environments for FakeRemoteBackend {
    fn plan(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
    ) -> Result<EnvironmentSpec> {
        self.inner.plan(plan, bundle_dir, space)
    }
    fn plan_with_steps(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[PlanStep],
        bundle: &str,
    ) -> Result<EnvironmentSpec> {
        self.inner
            .plan_with_steps(plan, bundle_dir, space, steps, bundle)
    }
    fn plan_on_image(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        steps: &[PlanStep],
        bundle: &str,
        image: &ImageUse,
    ) -> Result<EnvironmentSpec> {
        self.inner
            .plan_on_image(plan, bundle_dir, space, steps, bundle, image)
    }
    fn refused_on_image(&self, plan: &EnvironmentPlan, steps: &[PlanStep]) -> Result<()> {
        self.inner.refused_on_image(plan, steps)
    }

    fn able_to_build(&self, plan: &EnvironmentPlan) -> BoxFuture<'_, Result<()>> {
        self.inner.able_to_build(plan)
    }

    fn check_binary(
        &self,
        bundle_dir: &Path,
        path: &str,
        max: u64,
    ) -> Result<openseat_types::plan::CheckedBinary> {
        self.inner.check_binary(bundle_dir, path, max)
    }
    fn platform_changed(&self, key: &str) -> Option<bool> {
        self.inner.platform_changed(key)
    }
    fn remove(&self, key: &str, still_unused: Option<ReplaceCheck>) -> BoxFuture<'_, Result<()>> {
        self.inner.remove(key, still_unused)
    }
    fn heal(&self, key: &str) -> BoxFuture<'_, Result<()>> {
        self.inner.heal(key)
    }
    fn heal_bare(&self) -> BoxFuture<'_, Vec<(String, Error)>> {
        self.inner.heal_bare()
    }
    fn resolve(&self, request: ResolveRequest, log: LogSink) -> BoxFuture<'_, Result<Resolved>> {
        Environments::resolve(&self.inner, request, log)
    }
    fn discard_resolution(&self, id: BuildId) -> BoxFuture<'_, Result<()>> {
        Environments::discard_resolution(&self.inner, id)
    }
    fn environment_missing(&self, path: &Path) -> BoxFuture<'_, std::io::Result<bool>> {
        Environments::environment_missing(&self.inner, path)
    }
}
