//! A backend as the Hub uses it: every unit gets its Hub socket before it
//! starts and loses it when it ends. Each backend of the set is wrapped on
//! its own, so that a unit's socket is made on the backend it runs on.

use super::HubSockets;
use openseat_exec::env::{ResolveRequest, Resolved};
use openseat_exec::set::KindBackend;
use openseat_exec::{
    BoxFuture, BoxStream, Capabilities, Check, DynBackend, EnvironmentRef, EnvironmentSpec,
    Environments, FoundImage, HubSocketPlace, ImageUse, InstanceRef, ListedInstance, LogSink,
    LogStream, MadeVolume, ProbeResult, RunRef, Status, VolumeSupport, VolumeUse,
};
use openseat_types::api::hub_socket::HUB_SOCKET_ENV;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::helper_protocol::ProbeCheck;
use openseat_types::id::BuildId;
use openseat_types::id::{InstanceId, SpaceId, VersionId, VolumeId};
use openseat_types::plan::{EnvironmentPlan, PlanStep};
use openseat_types::spec::{InstanceSpec, RunFinished, RunSpec, RunStatus};
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Wraps one backend of the Hub. What it adds: the unit's Hub socket, bound
/// before the start and named in `OPENSEAT_HUB_SOCKET`, released at the
/// stop, and bound again for each running instance the backend lists
/// (adoption after a restart of the Hub).
pub struct SocketBackend {
    inner: Arc<dyn KindBackend>,
    sockets: Arc<HubSockets>,
}

impl SocketBackend {
    pub fn new(inner: Arc<dyn KindBackend>, sockets: Arc<HubSockets>) -> Self {
        Self { inner, sockets }
    }

    /// Makes the unit's directory and binds its socket. Returns the path
    /// the unit is given; none for a relayed place (C22), where the Hub
    /// binds nothing and the unit's kind offers the socket itself.
    async fn open(
        &self,
        space: SpaceId,
        id: &InstanceId,
        version: VersionId,
        state: Option<String>,
    ) -> Result<Option<PathBuf>> {
        let place: HubSocketPlace = self.inner.hub_socket_dir(space, id).await?;
        if matches!(place, HubSocketPlace::Relayed) {
            self.sockets.bind_relayed(id, space, version, state);
            return Ok(None);
        }
        self.sockets
            .bind(&place, id, space, version, state)
            .map(Some)
            .map_err(|e| {
                Error::new(
                    if e.kind() == std::io::ErrorKind::StorageFull {
                        ErrorCode::StorageNoSpace
                    } else {
                        ErrorCode::InstanceLost
                    },
                    format!("the unit's Hub socket cannot be made: {e}"),
                )
            })
    }

    /// Releases the unit's context and takes its place away (the end of
    /// a unit, or a Hub that lets its units go).
    pub async fn close(&self, id: &InstanceId) {
        self.sockets.release(id);
        if let Err(e) = self.inner.remove_hub_socket_dir(id).await {
            tracing::warn!(instance = %id, "the unit's Hub socket directory was not removed: {}", e.message);
        }
    }

    /// Binds the socket of a unit that runs already, in the directory it
    /// has; for adoption. A unit whose directory is gone keeps running
    /// without a socket. The state it was made from is not known any
    /// more, so it withholds the owner's token from its space (B13).
    pub async fn adopt(&self, space: SpaceId, id: &InstanceId, version: VersionId) {
        self.adopt_all(&[(space, id.clone(), version)]).await;
    }

    /// [`SocketBackend::adopt`] for many units at once, with the backend's
    /// directories listed once for all of them, not once for each (a
    /// remote kind reads its rows to list them).
    pub async fn adopt_all(&self, units: &[(SpaceId, InstanceId, VersionId)]) {
        let todo: Vec<_> = units
            .iter()
            .filter(|(_, id, _)| !self.sockets.is_bound(id))
            .collect();
        if todo.is_empty() {
            return;
        }
        let dirs: std::collections::HashSet<InstanceId> = match self.inner.hub_socket_dirs().await {
            Ok(dirs) => dirs.into_iter().collect(),
            Err(e) => {
                tracing::warn!("the Hub socket directories cannot be listed: {}", e.message);
                return;
            }
        };
        for (space, id, version) in todo {
            if !dirs.contains(id) {
                continue;
            }
            if let Err(e) = self.open(*space, id, *version, None).await {
                tracing::warn!(instance = %id, "the unit's Hub socket was not bound again: {}", e.message);
            }
        }
    }

    /// Removes the directories of units on this backend that are not
    /// served. Called once every running unit of the backend was adopted.
    /// The directories of `kept`, units that may still run though no
    /// backend could be named for them, stay.
    pub async fn sweep(&self, kept: &std::collections::HashSet<InstanceId>) -> usize {
        let Ok(dirs) = self.inner.hub_socket_dirs().await else {
            return 0;
        };
        let mut removed = 0;
        for id in dirs {
            if !self.sockets.is_bound(&id)
                && !kept.contains(&id)
                && self.inner.remove_hub_socket_dir(&id).await.is_ok()
            {
                removed += 1;
            }
        }
        removed
    }
}

impl DynBackend for SocketBackend {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    fn prepare(
        &self,
        spec: EnvironmentSpec,
        log: LogSink,
    ) -> BoxFuture<'_, Result<EnvironmentRef>> {
        self.inner.prepare(spec, log)
    }

    fn start(&self, mut spec: InstanceSpec) -> BoxFuture<'_, Result<InstanceRef>> {
        Box::pin(async move {
            let id = spec.instance_id.clone();
            let socket = self.open(spec.space_id, &id, spec.version_id, None).await?;
            if let Some(socket) = socket {
                spec.env.insert(
                    HUB_SOCKET_ENV.to_owned(),
                    socket.to_string_lossy().into_owned(),
                );
            }
            let started = self.inner.start(spec).await;
            if started.is_err() {
                self.close(&id).await;
            }
            started
        })
    }

    fn stop<'a>(&'a self, instance: &'a InstanceRef, grace: Duration) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let stopped = self.inner.stop(instance, grace).await;
            if stopped.is_ok() {
                self.close(&instance.instance_id).await;
            }
            stopped
        })
    }

    fn list(&self) -> BoxFuture<'_, Result<Vec<ListedInstance>>> {
        Box::pin(async move {
            let listed = self.inner.list().await?;
            let units: Vec<_> = listed
                .iter()
                .filter_map(|unit| match (&unit.metadata, &unit.status) {
                    (Some(metadata), Status::Starting | Status::Running) => Some((
                        metadata.space_id,
                        unit.instance.instance_id.clone(),
                        metadata.version_id,
                    )),
                    _ => None,
                })
                .collect();
            self.adopt_all(&units).await;
            Ok(listed)
        })
    }

    fn status<'a>(&'a self, instance: &'a InstanceRef) -> BoxFuture<'a, Result<Status>> {
        self.inner.status(instance)
    }

    fn probe<'a>(
        &'a self,
        instance: &'a InstanceRef,
        check: &'a Check,
    ) -> BoxFuture<'a, ProbeResult> {
        self.inner.probe(instance, check)
    }

    fn connect<'a>(&'a self, instance: &'a InstanceRef) -> BoxFuture<'a, Result<BoxStream>> {
        self.inner.connect(instance)
    }

    fn logs<'a>(
        &'a self,
        instance: &'a InstanceRef,
        from_offset: u64,
        follow: bool,
    ) -> BoxFuture<'a, Result<LogStream>> {
        self.inner.logs(instance, from_offset, follow)
    }

    fn prepare_space(&self, space: SpaceId) -> BoxFuture<'_, Result<PathBuf>> {
        self.inner.prepare_space(space)
    }

    fn remove_space(&self, space: SpaceId) -> BoxFuture<'_, Result<()>> {
        self.inner.remove_space(space)
    }

    fn start_run(&self, mut spec: RunSpec) -> BoxFuture<'_, Result<RunRef>> {
        Box::pin(async move {
            let id = spec.instance_id.clone();
            let state = spec.state.take();
            let socket = self
                .open(spec.space_id, &id, spec.version_id, state)
                .await?;
            if let Some(socket) = socket {
                spec.env.insert(
                    HUB_SOCKET_ENV.to_owned(),
                    socket.to_string_lossy().into_owned(),
                );
            }
            let started = self.inner.start_run(spec).await;
            if started.is_err() {
                self.close(&id).await;
            }
            started
        })
    }

    fn run_status<'a>(&'a self, run: &'a RunRef) -> BoxFuture<'a, Result<RunStatus>> {
        self.inner.run_status(run)
    }

    fn run_was_started<'a>(&'a self, run: &'a RunRef) -> BoxFuture<'a, Option<bool>> {
        self.inner.run_was_started(run)
    }

    fn runtime_refusal(&self) -> Option<String> {
        self.inner.runtime_refusal()
    }

    fn retry_runtime(&self) -> BoxFuture<'_, Result<()>> {
        self.inner.retry_runtime()
    }

    fn runtime_test(&self) -> bool {
        self.inner.runtime_test()
    }

    fn start_record_lasts(&self) -> bool {
        self.inner.start_record_lasts()
    }

    fn stop_run<'a>(&'a self, run: &'a RunRef, grace: Duration) -> BoxFuture<'a, Result<()>> {
        self.inner.stop_run(run, grace)
    }

    fn finish_run<'a>(
        &'a self,
        run: &'a RunRef,
        keep_output: bool,
    ) -> BoxFuture<'a, Result<RunFinished>> {
        Box::pin(async move {
            let finished = self.inner.finish_run(run, keep_output).await;
            // The run has ended: nothing answers on its socket any more,
            // and its directory goes.
            if finished.is_ok() {
                self.close(&run.instance_id).await;
            }
            finished
        })
    }

    fn remove_run<'a>(&'a self, run: &'a RunRef) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.sockets.release(&run.instance_id);
            self.inner.remove_run(run).await
        })
    }

    fn hub_socket_dir<'a>(
        &'a self,
        space: SpaceId,
        instance: &'a InstanceId,
    ) -> BoxFuture<'a, Result<HubSocketPlace>> {
        self.inner.hub_socket_dir(space, instance)
    }

    fn remove_hub_socket_dir<'a>(&'a self, instance: &'a InstanceId) -> BoxFuture<'a, Result<()>> {
        self.inner.remove_hub_socket_dir(instance)
    }

    fn hub_socket_dirs(&self) -> BoxFuture<'_, Result<Vec<InstanceId>>> {
        self.inner.hub_socket_dirs()
    }

    fn space_data_empty(&self, space: SpaceId) -> BoxFuture<'_, Result<bool>> {
        self.inner.space_data_empty(space)
    }

    fn hand_over_space(&self, space: SpaceId) -> BoxFuture<'_, Result<()>> {
        self.inner.hand_over_space(space)
    }

    fn take_space(&self, space: SpaceId) -> BoxFuture<'_, Result<PathBuf>> {
        self.inner.take_space(space)
    }

    fn space_data_size(&self, space: SpaceId) -> BoxFuture<'_, Result<Option<u64>>> {
        self.inner.space_data_size(space)
    }

    fn room_for_move(&self, bytes: u64) -> BoxFuture<'_, Result<()>> {
        self.inner.room_for_move(bytes)
    }

    fn move_refusal(
        &self,
        asked: &str,
        space: SpaceId,
        error: openseat_types::error::Error,
    ) -> openseat_types::error::Error {
        self.inner.move_refusal(asked, space, error)
    }

    fn establish(&self) -> BoxFuture<'_, Result<Capabilities>> {
        self.inner.establish()
    }

    fn housekeeping(&self) -> BoxFuture<'_, Result<()>> {
        self.inner.housekeeping()
    }

    fn kind_version(&self) -> String {
        self.inner.kind_version()
    }

    fn establish_needed(
        &self,
        last: Option<openseat_exec::LastEstablished>,
    ) -> BoxFuture<'_, bool> {
        self.inner.establish_needed(last)
    }

    fn attempts(&self) -> Option<Vec<ProbeCheck>> {
        self.inner.attempts()
    }

    fn images(&self) -> BoxFuture<'_, Result<Vec<FoundImage>>> {
        self.inner.images()
    }

    fn images_listed(&self) -> BoxFuture<'_, Result<Vec<FoundImage>>> {
        self.inner.images_listed()
    }

    fn unreadable_notes(&self) -> BoxFuture<'_, Vec<String>> {
        self.inner.unreadable_notes()
    }
    fn check_report(&self) -> BoxFuture<'_, openseat_exec::backend::KindReport> {
        self.inner.check_report()
    }

    fn move_run_deadline<'a>(
        &'a self,
        run: &'a RunRef,
        deadline: Duration,
        grace: Duration,
    ) -> BoxFuture<'a, Result<openseat_exec::backend::DeadlineSet>> {
        self.inner.move_run_deadline(run, deadline, grace)
    }

    fn move_instance_deadline<'a>(
        &'a self,
        instance: &'a InstanceRef,
        deadline: Duration,
        grace: Duration,
    ) -> BoxFuture<'a, Result<openseat_exec::backend::DeadlineSet>> {
        self.inner.move_instance_deadline(instance, deadline, grace)
    }

    fn deadline_before_start(
        &self,
        instance: &openseat_types::id::InstanceId,
        deadline: Duration,
        grace: Duration,
    ) {
        self.inner.deadline_before_start(instance, deadline, grace)
    }

    fn arms_new_instances(&self) -> bool {
        self.inner.arms_new_instances()
    }

    fn volume_support(&self) -> BoxFuture<'_, VolumeSupport> {
        self.inner.volume_support()
    }

    fn create_volume(
        &self,
        id: VolumeId,
        quota: u64,
        hard: bool,
        group: Option<u32>,
    ) -> BoxFuture<'_, Result<MadeVolume>> {
        self.inner.create_volume(id, quota, hard, group)
    }

    fn resize_volume(&self, id: VolumeId, quota: u64, hard: bool) -> BoxFuture<'_, Result<()>> {
        self.inner.resize_volume(id, quota, hard)
    }

    fn measure_volume(&self, id: VolumeId) -> BoxFuture<'_, Result<VolumeUse>> {
        self.inner.measure_volume(id)
    }

    fn remove_volume(&self, id: VolumeId) -> BoxFuture<'_, Result<bool>> {
        self.inner.remove_volume(id)
    }
}

/// Environments are the wrapped backend's: nothing of a socket is in them.
impl Environments for SocketBackend {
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

    fn caches_rust(&self) -> bool {
        self.inner.caches_rust()
    }

    fn plan_with_cache(
        &self,
        plan: &EnvironmentPlan,
        bundle_dir: &Path,
        space: SpaceId,
        cache: openseat_exec::env::BuildCache,
    ) -> Result<EnvironmentSpec> {
        self.inner.plan_with_cache(plan, bundle_dir, space, cache)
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

    fn remove(
        &self,
        key: &str,
        still_unused: Option<openseat_exec::ReplaceCheck>,
    ) -> BoxFuture<'_, Result<()>> {
        self.inner.remove(key, still_unused)
    }

    fn heal(&self, key: &str) -> BoxFuture<'_, Result<()>> {
        self.inner.heal(key)
    }

    fn heal_bare(&self) -> BoxFuture<'_, Vec<(String, Error)>> {
        self.inner.heal_bare()
    }

    fn resolve(&self, request: ResolveRequest, log: LogSink) -> BoxFuture<'_, Result<Resolved>> {
        self.inner.resolve(request, log)
    }

    fn discard_resolution(&self, id: BuildId) -> BoxFuture<'_, Result<()>> {
        self.inner.discard_resolution(id)
    }

    fn environment_missing(&self, path: &Path) -> BoxFuture<'_, std::io::Result<bool>> {
        self.inner.environment_missing(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_exec::fake::FakeBackend;
    use std::collections::HashSet;

    /// [4.1-B] F6: the sweep after adoption keeps the directory of a unit
    /// that no backend could be named for (a run whose version is recorded
    /// on no backend may still run), and removes the others that nothing
    /// serves.
    #[tokio::test]
    async fn a_sweep_keeps_the_directories_it_is_told_to_keep() {
        let fake = FakeBackend::new();
        let inner: Arc<dyn KindBackend> = Arc::new(fake.clone());
        let backend = SocketBackend::new(inner.clone(), Arc::new(HubSockets::new()));
        let space = SpaceId::new();
        let (kept, gone) = (InstanceId::new(), InstanceId::new());
        for id in [&kept, &gone] {
            inner.hub_socket_dir(space, id).await.unwrap();
        }
        let removed = backend.sweep(&HashSet::from([kept.clone()])).await;
        assert_eq!(removed, 1);
        assert_eq!(inner.hub_socket_dirs().await.unwrap(), vec![kept]);
    }

    /// C124(1): the wrapper the Hub puts around every backend forwards the
    /// putting right of cut-off builds, the removal of an environment,
    /// the images and the plan inside one to the backend it wraps.
    #[tokio::test]
    async fn the_wrapper_forwards_what_puts_cut_off_builds_right_and_the_images() {
        let fake = FakeBackend::new();
        let backend = SocketBackend::new(Arc::new(fake.clone()), Arc::new(HubSockets::new()));
        let key = "c".repeat(64);

        backend.heal(&key).await.unwrap();
        Environments::remove(&backend, &key, None).await.unwrap();
        assert_eq!(
            fake.healed(),
            [Some(key.clone()), Some(format!("removed {key}"))]
        );

        assert!(backend.images().await.unwrap().is_empty());
        let image = ImageUse {
            backend: "default".into(),
            id: "ab".repeat(32),
            platform: openseat_exec::env::Platform {
                os: "ubuntu".into(),
                os_version: "24.04".into(),
                arch: "x86_64".into(),
                libc: None,
            },
            interpreters: Default::default(),
            tools: Default::default(),
            r_platform: None,
            programs: None,
        };
        let plan = EnvironmentPlan::PythonUv {
            lockfile: "uv.lock".into(),
            python: None,
        };
        let refused = backend
            .plan_on_image(
                &plan,
                Path::new("/b"),
                SpaceId::new(),
                &[],
                "bundle",
                &image,
            )
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::RequestInvalid);
        assert_eq!(fake.asked(), ["images", "plan_on_image"]);

        // The check of an uploaded program (RS6): the wrapped backend's
        // answer, and not the default's, which refuses each.
        let bundle = tempfile::tempdir().unwrap();
        std::fs::write(bundle.path().join("app"), "\u{7f}ELF").unwrap();
        fake.set_environments(Arc::new(openseat_exec::env::EnvBuilder::new(
            openseat_types::paths::Layout::new(bundle.path().join("data"), "/run/x"),
            openseat_exec::env::BuildSettings::default(),
        )));
        let check = |of: &dyn Environments| of.check_binary(bundle.path(), "app", 1);
        let checked = check(&fake).unwrap_err();
        assert_eq!(checked.code, ErrorCode::BinaryTooLarge);
        let wrapped = check(&backend).unwrap_err();
        assert_eq!(wrapped.code, checked.code, "{wrapped}");

        // Whether the backend can build at all, asked at plan.
        fake.set_unable_to_build(openseat_types::error::Error::new(
            ErrorCode::PlanToolUnavailable,
            "the helper is of an earlier release",
        ));
        let unable = backend.able_to_build(&plan).await.unwrap_err();
        assert!(unable.message.contains("earlier release"), "{unable}");
        let refused = backend.refused_on_image(&plan, &[]).unwrap_err();
        assert!(refused.message.contains("earlier release"), "{refused}");
    }

    /// [C22] A unit of a remote kind has no socket here: the wrapper binds
    /// the unit's context and gives the unit no path, a stream pinned to
    /// the instance is served, and the unit's end releases it.
    #[tokio::test]
    async fn a_relayed_place_is_bound_without_a_socket_and_released_at_the_end() {
        use openseat_exec::fake_remote::FakeRemoteBackend;
        let dir = tempfile::tempdir().unwrap();
        let layout = openseat_types::paths::Layout::new(dir.path().join("d"), dir.path().join("r"));
        let remote = Arc::new(FakeRemoteBackend::new(layout, Default::default()));
        let sockets = Arc::new(HubSockets::new());
        let backend = SocketBackend::new(remote.clone(), Arc::clone(&sockets));
        let (space, id) = (SpaceId::new(), InstanceId::new());
        let opened = backend.open(space, &id, VersionId::new(), None).await;
        assert_eq!(opened.unwrap(), None);
        assert!(sockets.is_bound(&id));
        assert!(!layout_has_socket_dir(dir.path()));
        assert_eq!(remote.hub_socket_dirs().await.unwrap(), vec![id.clone()]);
        // Adopted again after a restart of the Hub: nothing changes.
        backend.adopt(space, &id, VersionId::new()).await;
        assert_eq!(sockets.bound(), vec![id.clone()]);
        // The sweep leaves the unit that is served, and the end releases it.
        assert_eq!(backend.sweep(&HashSet::new()).await, 0);
        backend.close(&id).await;
        assert!(!sockets.is_bound(&id));
        assert!(remote.hub_socket_dirs().await.unwrap().is_empty());
    }

    /// [6.2-B, L2] Adopting many units lists the backend's directories
    /// once, not once for each unit: a remote kind reads its rows for it.
    #[tokio::test]
    async fn adopting_many_units_lists_the_directories_once() {
        use openseat_exec::fake_remote::FakeRemoteBackend;
        let dir = tempfile::tempdir().unwrap();
        let layout = openseat_types::paths::Layout::new(dir.path().join("d"), dir.path().join("r"));
        let remote = Arc::new(FakeRemoteBackend::new(layout, Default::default()));
        let units: Vec<_> = (0..20)
            .map(|_| (SpaceId::new(), InstanceId::new(), VersionId::new()))
            .collect();
        for (space, id, _) in &units {
            remote.hub_socket_dir(*space, id).await.unwrap();
        }
        // A Hub started anew: nothing is bound yet.
        let sockets = Arc::new(HubSockets::new());
        let backend = SocketBackend::new(remote.clone(), Arc::clone(&sockets));
        let before = remote.dirs_listed();
        backend.adopt_all(&units).await;
        assert_eq!(remote.dirs_listed() - before, 1);
        assert_eq!(sockets.bound().len(), units.len());
        // All bound: nothing is listed again.
        backend.adopt_all(&units).await;
        assert_eq!(remote.dirs_listed() - before, 1);
    }

    fn layout_has_socket_dir(root: &Path) -> bool {
        std::fs::read_dir(root.join("r"))
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false)
    }
}
