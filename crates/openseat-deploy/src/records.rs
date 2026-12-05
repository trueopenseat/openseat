//! What the store records about backends, as the set of backends reads it
//! (stage 4): a space's backend, a version's, a run's (its version's, or,
//! for the render of a deployment whose version was never stored, its
//! space's), an environment's, and each backend's state. Read at every
//! call; nothing is kept here.

use openseat_exec::BoxFuture;
use openseat_exec::set::{BackendState, Records};
use openseat_store::repo::{BackendRepo, RunRepo};
use openseat_types::error::Result;
use openseat_types::id::{RunId, SpaceId, VersionId};
use std::sync::Arc;

/// [`Records`] over the store.
pub struct StoreRecords<S> {
    store: Arc<S>,
}

impl<S> StoreRecords<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self { store }
    }
}

impl<S: BackendRepo + RunRepo + 'static> Records for StoreRecords<S> {
    fn space(&self, space: SpaceId) -> BoxFuture<'_, Result<Option<String>>> {
        Box::pin(async move { Ok(self.store.space_backend(space).await?) })
    }

    /// Written only where nothing is recorded, then read, in one statement
    /// of the store (`record_space_backend`).
    fn record_space<'a>(&'a self, space: SpaceId, name: &'a str) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move { Ok(self.store.record_space_backend(space, name).await?) })
    }

    fn version(&self, version: VersionId) -> BoxFuture<'_, Result<Option<String>>> {
        Box::pin(async move { Ok(self.store.version_backend(version).await?) })
    }

    /// A run's version is stored when its deployment activates it. The
    /// render of a deployment that never got there has a version that was
    /// never stored: it ran on its space's backend, which the deployment
    /// recorded before it prepared anything (C54).
    fn run(&self, run: RunId) -> BoxFuture<'_, Result<Option<String>>> {
        Box::pin(async move {
            if let Some(name) = self.store.run_backend(run).await? {
                return Ok(Some(name));
            }
            match self.store.run(run).await? {
                Some(row) => Ok(self.store.space_backend(row.space_id).await?),
                None => Ok(None),
            }
        })
    }

    fn environment<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<String>>> {
        Box::pin(async move { Ok(self.store.environment_backend(key).await?) })
    }

    /// A state the store holds and this release does not know is read as
    /// `stopped`: nothing starts on a backend whose state is not clear.
    fn state<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<BackendState>>> {
        Box::pin(async move {
            let Some(text) = self.store.backend_state(name).await? else {
                return Ok(None);
            };
            match BackendState::parse(&text) {
                Some(state) => Ok(Some(state)),
                None => {
                    tracing::warn!(
                        "the backend `{name}` has the state `{text}` in the database, which this \
                         release does not know; nothing starts on it"
                    );
                    Ok(Some(BackendState::Stopped))
                }
            }
        })
    }
}
