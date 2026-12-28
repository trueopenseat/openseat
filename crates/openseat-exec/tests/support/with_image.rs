//! The `podman` kind for the shared cases, which name no image and no group:
//! what the Hub gives a spec and a volume is given here.

use openseat_exec::backend::{
    Backend, BoxStream, Capabilities, Check, DeadlineSet, EnvironmentRef, EnvironmentSpec,
    FoundImage, HubSocketPlace, InstanceRef, LastEstablished, ListedInstance, LogSink, MadeVolume,
    ProbeResult, RunRef, Status, VolumeSupport, VolumeUse,
};
use openseat_exec::logs::LogStream;
use openseat_exec::podman::PodmanBackend;
use openseat_exec::set::MemoryRecords;
use openseat_types::error::Result;
use openseat_types::helper_protocol::ProbeCheck;
use openseat_types::id::{InstanceId, SpaceId, VolumeId};
use openseat_types::podman::DEFAULT_VOLUME_GIDS;
use openseat_types::spec::{InstanceSpec, RunFinished, RunSpec, RunStatus};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// The kind, with the first image named in every instance's spec.
///
/// It also gives each volume its group and records it, as the Hub does: the
/// shared cases name none.
pub struct WithImage {
    pub inner: PodmanBackend,
    records: Arc<MemoryRecords>,
    image: String,
    next_group: AtomicU32,
}

impl WithImage {
    pub fn new(inner: PodmanBackend, records: Arc<MemoryRecords>, image: &str) -> WithImage {
        WithImage {
            inner,
            records,
            image: image.to_owned(),
            next_group: AtomicU32::new(DEFAULT_VOLUME_GIDS.0),
        }
    }
}

impl Backend for WithImage {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
    async fn prepare(&self, spec: EnvironmentSpec, log: LogSink) -> Result<EnvironmentRef> {
        self.inner.prepare(spec, log).await
    }
    async fn start(&self, mut spec: InstanceSpec) -> Result<InstanceRef> {
        spec.image.get_or_insert_with(|| self.image.clone());
        self.records.add_space(spec.space_id);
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
        self.inner.connect(instance).await
    }
    async fn logs(&self, instance: &InstanceRef, from: u64, follow: bool) -> Result<LogStream> {
        self.inner.logs(instance, from, follow).await
    }
    async fn prepare_space(&self, space: SpaceId) -> Result<PathBuf> {
        self.records.add_space(space);
        self.inner.prepare_space(space).await
    }
    async fn remove_space(&self, space: SpaceId) -> Result<()> {
        self.inner.remove_space(space).await
    }
    async fn start_run(&self, mut spec: RunSpec) -> Result<RunRef> {
        spec.image.get_or_insert_with(|| self.image.clone());
        self.records.add_space(spec.space_id);
        self.inner.start_run(spec).await
    }
    async fn run_status(&self, run: &RunRef) -> Result<RunStatus> {
        self.inner.run_status(run).await
    }
    async fn run_was_started(&self, run: &RunRef) -> Option<bool> {
        self.inner.run_was_started(run).await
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
    fn start_record_lasts(&self) -> bool {
        self.inner.start_record_lasts()
    }
    async fn stop_run(&self, run: &RunRef, grace: Duration) -> Result<()> {
        self.inner.stop_run(run, grace).await
    }
    async fn finish_run(&self, run: &RunRef, keep_output: bool) -> Result<RunFinished> {
        self.inner.finish_run(run, keep_output).await
    }
    async fn remove_run(&self, run: &RunRef) -> Result<()> {
        self.inner.remove_run(run).await
    }
    async fn hub_socket_dir(
        &self,
        space: SpaceId,
        instance: &InstanceId,
    ) -> Result<HubSocketPlace> {
        self.inner.hub_socket_dir(space, instance).await
    }
    async fn remove_hub_socket_dir(&self, instance: &InstanceId) -> Result<()> {
        self.inner.remove_hub_socket_dir(instance).await
    }
    async fn hub_socket_dirs(&self) -> Result<Vec<InstanceId>> {
        self.inner.hub_socket_dirs().await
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
    fn move_refusal(
        &self,
        asked: &str,
        space: SpaceId,
        error: openseat_types::error::Error,
    ) -> openseat_types::error::Error {
        self.inner.move_refusal(asked, space, error)
    }
    async fn establish(&self) -> Result<Capabilities> {
        self.inner.establish().await
    }
    async fn housekeeping(&self) -> Result<()> {
        self.inner.housekeeping().await
    }
    fn kind_version(&self) -> String {
        self.inner.kind_version()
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
    async fn images_listed(&self) -> Result<Vec<FoundImage>> {
        self.inner.images_listed().await
    }
    async fn unreadable_notes(&self) -> Vec<String> {
        self.inner.unreadable_notes().await
    }
    // The trait answers these three for a kind that has no moving
    // deadline; the kind's own answers are what the suite is to judge.
    async fn move_run_deadline(
        &self,
        run: &RunRef,
        deadline: Duration,
        grace: Duration,
    ) -> Result<DeadlineSet> {
        self.inner.move_run_deadline(run, deadline, grace).await
    }
    async fn move_instance_deadline(
        &self,
        instance: &InstanceRef,
        deadline: Duration,
        grace: Duration,
    ) -> Result<DeadlineSet> {
        self.inner
            .move_instance_deadline(instance, deadline, grace)
            .await
    }
    fn deadline_before_start(&self, instance: &InstanceId, deadline: Duration, grace: Duration) {
        self.inner.deadline_before_start(instance, deadline, grace);
    }
    async fn volume_support(&self) -> VolumeSupport {
        self.inner.volume_support().await
    }
    async fn create_volume(
        &self,
        id: VolumeId,
        quota: u64,
        hard: bool,
        group: Option<u32>,
    ) -> Result<MadeVolume> {
        let group = group.unwrap_or_else(|| self.next_group.fetch_add(1, Ordering::SeqCst));
        let made = self
            .inner
            .create_volume(id, quota, hard, Some(group))
            .await?;
        self.records.set_volume_group(id, made.group_id);
        Ok(made)
    }
    async fn resize_volume(&self, id: VolumeId, quota: u64, hard: bool) -> Result<()> {
        self.inner.resize_volume(id, quota, hard).await
    }
    async fn measure_volume(&self, id: VolumeId) -> Result<VolumeUse> {
        self.inner.measure_volume(id).await
    }
    async fn remove_volume(&self, id: VolumeId) -> Result<bool> {
        self.inner.remove_volume(id).await
    }
}
