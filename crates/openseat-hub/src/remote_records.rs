//! The remote kind's rows over the Hub's store (stage 6, piece 6.1-B;
//! §6, C32, C33): what the kind's machine keeps in `remote_instances` and
//! `member_pods`, and the proof that a holder is gone from the members'
//! table.

use std::sync::Arc;

use openseat_exec::backend::BoxFuture;
use openseat_exec::remote::records::{Holders, RemoteRecords};
use openseat_store::HubStore;
use openseat_store::repo::{MemberRepo, RemoteRepo};
use openseat_types::error::Result;
use openseat_types::id::{InstanceId, NodeId};
use openseat_types::remote::{MemberPod, RemoteChange, RemoteInstance};

/// The rows in the Hub's database.
#[derive(Clone)]
pub struct StoreRecords(pub HubStore);

impl RemoteRecords for StoreRecords {
    fn insert<'a>(&'a self, row: &'a RemoteInstance) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move { Ok(self.0.insert_remote_instance(row).await?) })
    }
    fn insert_counted<'a>(
        &'a self,
        row: &'a RemoteInstance,
        room: &'a openseat_types::remote::Room,
    ) -> BoxFuture<'a, Result<openseat_types::remote::Inserted>> {
        Box::pin(async move { Ok(self.0.insert_counted_remote_instance(row, room).await?) })
    }
    fn get<'a>(&'a self, id: &'a InstanceId) -> BoxFuture<'a, Result<Option<RemoteInstance>>> {
        Box::pin(async move { Ok(self.0.remote_instance(id).await?) })
    }
    fn list<'a>(
        &'a self,
        backend: Option<&'a str>,
        open_only: bool,
    ) -> BoxFuture<'a, Result<Vec<RemoteInstance>>> {
        Box::pin(async move { Ok(self.0.remote_instances(backend, open_only).await?) })
    }
    fn change<'a>(
        &'a self,
        id: &'a InstanceId,
        member_id: &'a str,
        epoch: i64,
        change: &'a RemoteChange,
    ) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            Ok(self
                .0
                .change_remote_instance(id, member_id, epoch, change)
                .await?)
        })
    }
    fn take<'a>(
        &'a self,
        id: &'a InstanceId,
        from: (&'a str, i64),
        member_id: &'a str,
        owner_name: &'a str,
        epoch: i64,
    ) -> BoxFuture<'a, Result<Option<RemoteInstance>>> {
        Box::pin(async move {
            Ok(self
                .0
                .take_remote_instance(id, from, member_id, owner_name, epoch)
                .await?)
        })
    }
    fn highest_epoch(&self) -> BoxFuture<'_, Result<i64>> {
        Box::pin(async move { Ok(self.0.highest_remote_epoch().await?) })
    }
    fn delete_ended(&self, ended_before: i64) -> BoxFuture<'_, Result<u64>> {
        Box::pin(async move { Ok(self.0.delete_ended_remote_instances(ended_before).await?) })
    }
    fn set_member_pod<'a>(&'a self, row: &'a MemberPod) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move { Ok(self.0.set_member_pod(row).await?) })
    }
    fn member_pod<'a>(&'a self, member_id: &'a str) -> BoxFuture<'a, Result<Option<MemberPod>>> {
        Box::pin(async move { Ok(self.0.member_pod(member_id).await?) })
    }
}

/// Whether this process's member still holds: read often, cheaply.
pub type StillHolds = Arc<dyn Fn() -> bool + Send + Sync>;

/// A holder is gone when the members' table has no row of it, or its row is
/// ended (S5 C83): its instances may then be taken over.
///
/// Whether this process's own member still holds ([`Holders::holds`];
/// piece 6.1-G) is the membership's word, given by
/// [`StoreHolders::while_current`]: without it (a command, a test) it
/// always holds.
#[derive(Clone)]
pub struct StoreHolders {
    store: HubStore,
    current: Option<StillHolds>,
}

impl StoreHolders {
    pub fn new(store: HubStore) -> StoreHolders {
        StoreHolders {
            store,
            current: None,
        }
    }

    /// This process's member holds while `current` answers `true`.
    #[must_use]
    pub fn while_current(mut self, current: StillHolds) -> StoreHolders {
        self.current = Some(current);
        self
    }
}

impl Holders for StoreHolders {
    fn is_gone<'a>(&'a self, member_id: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            let id = NodeId(member_id.to_owned());
            match self.store.member(&id).await {
                Ok(Some(m)) => m.ended_at.is_some(),
                Ok(None) => true,
                // Not known: not gone.
                Err(_) => false,
            }
        })
    }

    fn holds(&self) -> bool {
        self.current.as_ref().is_none_or(|current| current())
    }
}
