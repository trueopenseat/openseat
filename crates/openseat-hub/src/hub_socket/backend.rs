//! The backend as the Hub uses it: every unit gets its Hub socket before
//! it starts and loses it when it ends.

use super::HubSockets;
use openseat_exec::{
    BoxFuture, Capabilities, Check, DynBackend, EnvironmentRef, EnvironmentSpec, HubSocketPlace,
    InstanceRef, ListedInstance, LogSink, LogStream, ProbeResult, RunRef, Status,
};
use openseat_types::api::hub_socket::HUB_SOCKET_ENV;
use openseat_types::error::{Error, ErrorCode, Result};
use openseat_types::id::{InstanceId, SpaceId, VersionId};
use openseat_types::spec::{InstanceSpec, RunFinished, RunSpec, RunStatus};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixStream;

/// Wraps the Hub's backend. What it adds: the unit's Hub socket, bound
/// before the start and named in `OPENSEAT_HUB_SOCKET`, released at the
/// stop, and bound again for each running instance the backend lists
/// (adoption after a restart of the Hub).
pub struct SocketBackend {
    inner: Arc<dyn DynBackend>,
    sockets: Arc<HubSockets>,
}

impl SocketBackend {
    pub fn new(inner: Arc<dyn DynBackend>, sockets: Arc<HubSockets>) -> Self {
        Self { inner, sockets }
    }

    /// Makes the unit's directory and binds its socket. Returns the path
    /// the unit is given.
    async fn open(
        &self,
        space: SpaceId,
        id: &InstanceId,
        version: VersionId,
        state: Option<String>,
    ) -> Result<PathBuf> {
        let place: HubSocketPlace = self.inner.hub_socket_dir(space, id).await?;
        self.sockets
            .bind(&place, id, space, version, state)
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

    async fn close(&self, id: &InstanceId) {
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
        if self.sockets.is_bound(id) {
            return;
        }
        match self.inner.hub_socket_dirs().await {
            Ok(dirs) if dirs.contains(id) => {}
            Ok(_) => return,
            Err(e) => {
                tracing::warn!("the Hub socket directories cannot be listed: {}", e.message);
                return;
            }
        }
        if let Err(e) = self.open(space, id, version, None).await {
            tracing::warn!(instance = %id, "the unit's Hub socket was not bound again: {}", e.message);
        }
    }

    /// Removes the directories of units that are not served. Called once
    /// every running unit was adopted.
    pub async fn sweep(&self) -> usize {
        let Ok(dirs) = self.inner.hub_socket_dirs().await else {
            return 0;
        };
        let mut removed = 0;
        for id in dirs {
            if !self.sockets.is_bound(&id) && self.inner.remove_hub_socket_dir(&id).await.is_ok() {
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
            spec.env.insert(
                HUB_SOCKET_ENV.to_owned(),
                socket.to_string_lossy().into_owned(),
            );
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
            for unit in &listed {
                if let (Some(metadata), Status::Starting | Status::Running) =
                    (&unit.metadata, &unit.status)
                {
                    self.adopt(
                        metadata.space_id,
                        &unit.instance.instance_id,
                        metadata.version_id,
                    )
                    .await;
                }
            }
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

    fn connect<'a>(&'a self, instance: &'a InstanceRef) -> BoxFuture<'a, Result<UnixStream>> {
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
            spec.env.insert(
                HUB_SOCKET_ENV.to_owned(),
                socket.to_string_lossy().into_owned(),
            );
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
}
