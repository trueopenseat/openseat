//! The remote kind's rows over the Hub's store (stage 6, piece 6.1-B;
//! §6, C32, C33): what the kind's machine keeps in `remote_instances` and
//! `member_pods`, and the proof that a holder is gone from the members'
//! table.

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
        member_id: &'a str,
        owner_name: &'a str,
        epoch: i64,
    ) -> BoxFuture<'a, Result<Option<RemoteInstance>>> {
        Box::pin(async move {
            Ok(self
                .0
                .take_remote_instance(id, member_id, owner_name, epoch)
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

/// A holder is gone when the members' table has no row of it, or its row is
/// ended (S5 C83): its instances may then be taken over.
#[derive(Clone)]
pub struct StoreHolders(pub HubStore);

impl Holders for StoreHolders {
    fn is_gone<'a>(&'a self, member_id: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            let id = NodeId(member_id.to_owned());
            match self.0.member(&id).await {
                Ok(Some(m)) => m.ended_at.is_some(),
                Ok(None) => true,
                // Not known: not gone.
                Err(_) => false,
            }
        })
    }
}
