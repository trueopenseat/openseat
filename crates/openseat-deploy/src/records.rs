//! What the store records about backends, as the set of backends reads it
//! (stage 4): a space's backend, a version's, a run's (its version's, or,
//! for the render of a deployment whose version row was never stored, its
//! space's), an environment's, and each backend's state. Read at every
//! call; nothing is kept here.

use openseat_exec::BoxFuture;
use openseat_exec::set::{AbsentImages, BackendState, Records, StoredUid};
use openseat_store::repo::{
    BackendRepo, CargoCacheRepo, DeploymentRepo, ImageRepo, RebuildRepo, RunRepo, SpaceRepo,
    VolumeRepo,
};
use openseat_types::error::Result;
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::{RunId, SpaceId, VersionId, VolumeId};
use std::sync::Arc;

/// [`Records`] over the store.
pub struct StoreRecords<S> {
    store: Arc<S>,
    /// The image ids backends last found absent (piece 4.3-I): in memory,
    /// as found at the housekeeping and at a start; never stored.
    absent: AbsentImages,
}

impl<S> StoreRecords<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self {
            store,
            absent: AbsentImages::default(),
        }
    }
}

impl<S> Records for StoreRecords<S>
where
    S: BackendRepo
        + CargoCacheRepo
        + DeploymentRepo
        + ImageRepo
        + RebuildRepo
        + RunRepo
        + SpaceRepo
        + VolumeRepo
        + 'static,
{
    /// Read from the database at each question. One that does not answer is a
    /// "no".
    fn still_current(&self) -> Option<openseat_exec::env::StillCurrent> {
        let store = Arc::clone(&self.store);
        Some(Arc::new(move |space, generation| {
            let store = Arc::clone(&store);
            Box::pin(async move {
                match store.cargo_cache_generation(space).await {
                    Ok(now) => now == generation,
                    Err(e) => {
                        tracing::warn!("whether a cache was cleared is not known: {e}");
                        false
                    }
                }
            })
        }))
    }

    fn volume_group(&self, id: VolumeId) -> BoxFuture<'_, Result<Option<u32>>> {
        Box::pin(async move {
            let volume = self.store.volume(id).await?.ok_or_else(|| {
                Error::new(
                    ErrorCode::VolumeNotFound,
                    format!("there is no volume {id}"),
                )
            })?;
            Ok(volume.group_id.and_then(|group| u32::try_from(group).ok()))
        })
    }

    /// A move is a rebuild with a target: a space of the running rebuild,
    /// or of one a stopped Hub left unsettled, that is `deploying` with a
    /// phase of its move (C147(4)).
    fn move_under_way(&self, space: SpaceId) -> BoxFuture<'_, Result<Option<bool>>> {
        Box::pin(async move {
            let mut rebuilds = self.store.unsettled_rebuilds().await?;
            rebuilds.extend(self.store.running_rebuild().await?);
            Ok(Some(rebuilds.iter().any(|(_, rows)| {
                rows.iter().any(|r| {
                    r.space_id == space
                        && r.phase.is_some()
                        && r.state == openseat_types::api::rebuilds::RebuildSpaceState::Deploying
                })
            })))
        })
    }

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

    /// A run's backend is its version's (C53). A run's version is stored
    /// when its deployment activates it. The render of a deployment that
    /// never got there has a version row that was never stored: it ran on
    /// its space's backend, which the deployment recorded before it
    /// prepared anything (C54). Only then is the space's backend read. A
    /// version row that is stored with no backend (a row of an upgraded
    /// installation that is not assigned yet) is on none: its space may
    /// have been moved since, and its run is not sent there.
    fn run(&self, run: RunId) -> BoxFuture<'_, Result<Option<String>>> {
        Box::pin(async move {
            if let Some(name) = self.store.run_backend(run).await? {
                return Ok(Some(name));
            }
            let Some(row) = self.store.run(run).await? else {
                return Ok(None);
            };
            if self.store.version(row.version_id).await?.is_some() {
                return Ok(None);
            }
            Ok(self.store.space_backend(row.space_id).await?)
        })
    }

    fn environment<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<String>>> {
        Box::pin(async move { Ok(self.store.environment_backend(key).await?) })
    }

    /// A state the store cannot read is the store's error, and nothing
    /// starts on that backend.
    fn state<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<BackendState>>> {
        Box::pin(async move { Ok(self.store.backend_state(name).await?) })
    }

    /// The space's container-side id, from the store (stage 4.3, C76,
    /// C125(1)): also a deleted space's while it is being released.
    fn container_uid(&self, space: SpaceId) -> BoxFuture<'_, Result<Option<u32>>> {
        Box::pin(async move { Ok(self.store.container_uid(space).await?) })
    }

    /// The lowest free id, written in one step of the store
    /// (`allocate_container_uid`), which keeps two allocations at once
    /// apart on both databases.
    fn allocate_container_uid(
        &self,
        space: SpaceId,
        first: u32,
        last: u32,
    ) -> BoxFuture<'_, Result<Option<u32>>> {
        Box::pin(async move {
            Ok(self
                .store
                .allocate_container_uid(space, first, last)
                .await?)
        })
    }

    /// Every id the store holds, in use or being released.
    fn container_uids(&self) -> BoxFuture<'_, Result<Vec<StoredUid>>> {
        Box::pin(async move { Ok(self.store.container_uids().await?) })
    }

    /// Every image id a stored version or an environment row refers to
    /// (piece 4.3-I): a version that can still run an instance or a job
    /// keeps its image's keep tag.
    ///
    /// An empty list while versions are stored is not taken as "nothing is
    /// needed" (C141(2)): it is answered as records that cannot tell, and
    /// the kind removes no keep tag.
    fn images_needed(&self) -> BoxFuture<'_, Result<Vec<String>>> {
        Box::pin(async move {
            let needed = self.store.images_needed().await?;
            if needed.is_empty() && self.store.versions_stored().await? {
                return Err(openseat_exec::error::unsupported_here(
                    "no stored version refers to an image while versions are stored: the keep \
                     tags are left as they are",
                ));
            }
            Ok(needed)
        })
    }

    fn note_images(&self, backend: &str, absent: &[String], present: &[String]) {
        self.absent.note(backend, absent, present);
    }

    fn images_absent(&self, backend: &str) -> Vec<String> {
        self.absent.of(backend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openseat_store::conformance::{space, user};
    use openseat_store::model::RemainKind;
    use openseat_store::repo::{RemainsRepo, UserRepo};
    use openseat_store::sqlite::SqliteStore;
    use openseat_types::error::ErrorCode;
    use openseat_types::event::Event;

    #[tokio::test]
    async fn container_uids_are_the_store_s() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            SqliteStore::open(&dir.path().join("hub.db"), 1)
                .await
                .unwrap(),
        );
        let owner = user("ada");
        store.insert_user(&owner).await.unwrap();
        let (one, two) = (space("one", &owner), space("two", &owner));
        store.insert_space(&one).await.unwrap();
        store.insert_space(&two).await.unwrap();
        let records = StoreRecords::new(store.clone());
        assert_eq!(records.container_uid(one.id).await.unwrap(), None);
        assert_eq!(
            records.allocate_container_uid(one.id, 7, 8).await.unwrap(),
            Some(7)
        );
        assert_eq!(
            records.allocate_container_uid(two.id, 7, 8).await.unwrap(),
            Some(8)
        );
        assert_eq!(records.container_uid(two.id).await.unwrap(), Some(8));
        assert_eq!(store.container_uid(one.id).await.unwrap(), Some(7));
        // A space the store does not have is the store's `not found`.
        assert!(records.container_uid(SpaceId::new()).await.is_err());
        // Deleted, its id is being released: read, listed, given to
        // nobody; once the store ends its last row of data, free again
        // (C132(1)).
        let three = space("three", &owner);
        store.insert_space(&three).await.unwrap();
        let event = Event::new("space.deleted", 1).space(one.id);
        assert!(
            store
                .delete_space_leaving(one.id, one.revision, &[], &event)
                .await
                .unwrap()
        );
        assert_eq!(records.container_uid(one.id).await.unwrap(), Some(7));
        assert_eq!(
            records.container_uids().await.unwrap(),
            vec![
                StoredUid {
                    space: one.id,
                    uid: 7,
                    releasing: true
                },
                StoredUid {
                    space: two.id,
                    uid: 8,
                    releasing: false
                },
            ]
        );
        assert_eq!(
            records
                .allocate_container_uid(three.id, 7, 8)
                .await
                .unwrap(),
            None
        );
        let rows = store.remains_of(one.id).await.unwrap();
        let data: Vec<_> = rows.iter().filter(|r| r.kind == RemainKind::Data).collect();
        assert_eq!(data.len(), 1, "{rows:#?}");
        assert!(store.delete_remain(data[0]).await.unwrap());
        assert_eq!(
            records.container_uid(one.id).await.unwrap_err().code,
            ErrorCode::RequestNotFound
        );
        assert_eq!(
            records
                .allocate_container_uid(three.id, 7, 8)
                .await
                .unwrap(),
            Some(7)
        );
    }

    /// C141(2): an empty list of ids while versions are stored is not
    /// "nothing is needed": it is answered `Unsupported`, and the kind
    /// removes no keep tag. Mutation caught: the empty list passed on.
    #[tokio::test]
    async fn an_empty_list_while_versions_exist_says_nothing() {
        use openseat_exec::set::Records;
        use openseat_store::conformance::{bundle, version};
        use openseat_store::repo::DeploymentRepo;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            SqliteStore::open(&dir.path().join("hub.db"), 1)
                .await
                .unwrap(),
        );
        let records = StoreRecords::new(store.clone());
        // Nothing stored: nothing needed, said as such.
        assert!(records.images_needed().await.unwrap().is_empty());
        let owner = user("ada");
        store.insert_user(&owner).await.unwrap();
        let one = space("one", &owner);
        store.insert_space(&one).await.unwrap();
        let files = bundle(&one, "one");
        store.insert_bundle(&files).await.unwrap();
        // A version on no image: the list is empty, and that is not
        // taken as an answer.
        let mut made = version(&files);
        made.image_id = None;
        store.insert_version(&made).await.unwrap();
        let e = records.images_needed().await.unwrap_err();
        assert_eq!(
            openseat_exec::error::Error::of(&e),
            Some(openseat_exec::error::Error::Unsupported),
            "{e}"
        );
        // A version on an id: the list.
        let mut on = version(&files);
        on.image_id = Some("a".repeat(64));
        store.insert_version(&on).await.unwrap();
        assert_eq!(records.images_needed().await.unwrap(), ["a".repeat(64)]);
    }
}
