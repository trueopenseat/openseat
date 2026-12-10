//! The `Placement` port over the store (stage 5, piece 5.2c1): where the
//! dispatcher asks for the places of the instances of this node. Every
//! call is about the member this process is now, written through the
//! handle that follows it; a refusal of the store is the dispatcher's
//! refusal.
//!
//! A Hub that is alone on a SQLite database sets none, and its dispatcher
//! decides alone ([`placement_for`] answers `None`).

use openseat_dispatch::{Dispatcher, Noted};
use openseat_store::{DatabaseKind, HubStore, model::PlaceClaim, repo::PlacementRepo};
use openseat_types::error::Result;
use openseat_types::id::{NodeId, SpaceId, UserId, VersionId};
use openseat_types::ports::{
    ClaimReason, Claimed, Dropped, PlaceLimits, Placement, PortFuture, RunningPlaces,
};
use std::sync::Arc;
use std::time::Duration;

/// The member this process is now: a new one after a rejoin.
pub type NodeOf = Arc<dyn Fn() -> NodeId + Send + Sync>;

/// The places of this node, kept in the store's tables.
pub struct StorePlacement {
    store: HubStore,
    node: NodeOf,
}

/// The `Placement` of a Hub on a database of a cluster, and `None` on
/// SQLite, where the Hub is alone (C126(7)).
pub fn placement_for(
    kind: DatabaseKind,
    store: HubStore,
    node: NodeOf,
) -> Option<Arc<dyn Placement>> {
    (kind != DatabaseKind::Sqlite).then(|| Arc::new(StorePlacement { store, node }) as _)
}

impl StorePlacement {
    /// For the tests of other modules: over any store.
    pub fn new(store: HubStore, node: NodeOf) -> Self {
        Self { store, node }
    }
}

impl Placement for StorePlacement {
    fn claim<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        limits: PlaceLimits,
        reason: ClaimReason,
        user: Option<UserId>,
    ) -> PortFuture<'a, Result<Claimed>> {
        Box::pin(async move {
            let claim = PlaceClaim {
                node: (self.node)(),
                space,
                version,
                wanted,
                limits,
                reason,
                user,
            };
            Ok(self.store.claim_place(&claim).await?)
        })
    }

    fn give_back<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        user: Option<UserId>,
    ) -> PortFuture<'a, Result<()>> {
        Box::pin(async move {
            let node = (self.node)();
            Ok(self
                .store
                .release_place(&node, space, version, wanted, user)
                .await?)
        })
    }

    fn shrink<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        wanted: i64,
        min: u32,
    ) -> PortFuture<'a, Result<bool>> {
        Box::pin(async move {
            let node = (self.node)();
            Ok(self
                .store
                .shrink_place(&node, space, version, wanted, min)
                .await?)
        })
    }

    fn restamp<'a>(
        &'a self,
        space: SpaceId,
        version: VersionId,
        from: i64,
        to: i64,
    ) -> PortFuture<'a, Result<bool>> {
        Box::pin(async move {
            let node = (self.node)();
            Ok(self
                .store
                .restamp_place(&node, space, version, from, to)
                .await?)
        })
    }

    fn declare<'a>(&'a self, space: SpaceId, wanted: i64, min: u32) -> PortFuture<'a, Result<()>> {
        Box::pin(async move {
            self.store.declare_place(space, wanted, min).await?;
            Ok(())
        })
    }

    fn compare<'a>(&'a self, running: &'a [RunningPlaces]) -> PortFuture<'a, Result<Vec<Dropped>>> {
        Box::pin(async move {
            let node = (self.node)();
            Ok(self.store.set_own_entries(&node, running).await?)
        })
    }
}

/// How often the poll for spaces below their minimum looks (C126).
pub const POLL_EVERY: Duration = Duration::from_secs(5);

/// How often the node's places are compared with what it runs.
pub const COMPARE_EVERY: Duration = Duration::from_secs(60);

/// What the poll does for a space the store says is below its minimum:
/// the dispatcher notes it, and a node that has no spec of the space, or
/// one built from another number, gets the spec again from the deployer.
pub type Respec = Arc<dyn Fn(SpaceId) + Send + Sync>;

/// One look at the spaces below their minimum.
///
/// The `poll` function of the deploy crate's `environment_trees` test
/// copies this loop and the stale callback in `startup.rs`; change them
/// together.
pub async fn poll_once(dispatcher: &Dispatcher, store: &HubStore, respec: &Respec) {
    let below = match store.below_minimum().await {
        Ok(below) => below,
        Err(e) => {
            tracing::debug!("the spaces below their minimum cannot be read now: {e}");
            return;
        }
    };
    for space in below {
        match dispatcher.below_minimum(space.space, space.wanted, space.missing) {
            Noted::Waits => {}
            Noted::NoSpec | Noted::Stale => respec(space.space),
        }
    }
}

/// One comparison of the node's places with what it runs: what runs
/// without a place and finds none is stopped, newest first, and
/// `space.over_limit` says so.
pub async fn compare_once(dispatcher: &Dispatcher) {
    match dispatcher.compare_places().await {
        Ok(report) => {
            if !report.stopped.is_empty() {
                tracing::warn!(
                    stopped = report.stopped.len(),
                    "instances without a place were stopped"
                );
            }
        }
        Err(e) => tracing::debug!("the places cannot be compared now: {}", e.message),
    }
}

/// Starts the task that polls for spaces below their minimum and
/// compares the places. It ends with the dispatcher.
pub fn start(dispatcher: Dispatcher, store: HubStore, respec: Respec) {
    tokio::spawn(async move {
        let mut compared = Duration::ZERO;
        loop {
            tokio::time::sleep(POLL_EVERY).await;
            if dispatcher.is_shut_down() {
                return;
            }
            poll_once(&dispatcher, &store, &respec).await;
            compared += POLL_EVERY;
            if compared >= COMPARE_EVERY {
                compared = Duration::ZERO;
                compare_once(&dispatcher).await;
            }
        }
    });
}
