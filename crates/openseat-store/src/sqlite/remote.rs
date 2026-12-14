//! `remote_instances` and `member_pods` (stage 6, piece 6.1-B; §6, C32,
//! C33).

use super::{SqliteStore, execute, fetch_list, fetch_opt, get, parsed, parsed_opt, word};
use crate::model::{MemberPod, Millis, RemoteInstance, RemoteKind, RemoteState};
use crate::repo::{RemoteRepo, StoreResult};
use openseat_types::id::InstanceId;
use sqlx::sqlite::SqliteRow;

fn remote_from(row: &SqliteRow) -> StoreResult<RemoteInstance> {
    let trusted: String = get(row, "trusted")?;
    Ok(RemoteInstance {
        id: parsed(row, "id")?,
        backend: get(row, "backend")?,
        member_id: get(row, "member_id")?,
        owner_name: get(row, "owner_name")?,
        owner_epoch: get(row, "owner_epoch")?,
        kind: word(row, "kind", RemoteKind::parse)?,
        space_id: parsed(row, "space_id")?,
        version_id: parsed(row, "version_id")?,
        spec_hash: get(row, "spec_hash")?,
        run_id: parsed_opt(row, "run_id")?,
        bound_user_id: parsed_opt(row, "bound_user_id")?,
        uid: get(row, "uid")?,
        nonce: get(row, "nonce")?,
        state: word(row, "state", RemoteState::parse)?,
        started_at: get(row, "started_at")?,
        asked_at: get(row, "asked_at")?,
        pod_uid: get(row, "pod_uid")?,
        address: get(row, "address")?,
        cert_fingerprint: get(row, "cert_fingerprint")?,
        image_id: get(row, "image_id")?,
        trusted: trusted
            .split(',')
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .collect(),
        authority: get(row, "authority")?,
        exit_code: get(row, "exit_code")?,
        exit_reason: get(row, "exit_reason")?,
        ended_at: get(row, "ended_at")?,
        finish: get(row, "finish")?,
        reason: get(row, "reason")?,
    })
}

fn member_pod_from(row: &SqliteRow) -> StoreResult<MemberPod> {
    Ok(MemberPod {
        member_id: get(row, "member_id")?,
        namespace: get(row, "namespace")?,
        pod_name: get(row, "pod_name")?,
        pod_uid: get(row, "pod_uid")?,
    })
}

impl RemoteRepo for SqliteStore {
    async fn insert_remote_instance(&self, row: &RemoteInstance) -> StoreResult<bool> {
        let stored = execute(
            sqlx::query(
                "INSERT INTO remote_instances (id, backend, member_id, owner_name, owner_epoch,
                    kind, space_id, version_id, spec_hash, run_id, bound_user_id, uid, nonce,
                    state, started_at, asked_at, pod_uid, address, cert_fingerprint, image_id,
                    trusted, authority, exit_code, exit_reason, ended_at, finish, reason)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                    ?, ?, ?, ?)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(row.id.to_string())
            .bind(&row.backend)
            .bind(&row.member_id)
            .bind(&row.owner_name)
            .bind(row.owner_epoch)
            .bind(row.kind.as_str())
            .bind(row.space_id.to_string())
            .bind(row.version_id.to_string())
            .bind(&row.spec_hash)
            .bind(row.run_id.as_ref().map(ToString::to_string))
            .bind(row.bound_user_id.as_ref().map(ToString::to_string))
            .bind(row.uid)
            .bind(&row.nonce)
            .bind(row.state.as_str())
            .bind(row.started_at)
            .bind(row.asked_at)
            .bind(&row.pod_uid)
            .bind(&row.address)
            .bind(&row.cert_fingerprint)
            .bind(&row.image_id)
            .bind(row.trusted.join(","))
            .bind(&row.authority)
            .bind(row.exit_code)
            .bind(&row.exit_reason)
            .bind(row.ended_at)
            .bind(&row.finish)
            .bind(&row.reason),
            &self.writer,
        )
        .await?;
        Ok(stored > 0)
    }

    async fn remote_instance(&self, id: &InstanceId) -> StoreResult<Option<RemoteInstance>> {
        fetch_opt(
            sqlx::query("SELECT * FROM remote_instances WHERE id = ?").bind(id.to_string()),
            &self.readers,
            remote_from,
        )
        .await
    }

    async fn remote_instances(
        &self,
        backend: Option<&str>,
        open_only: bool,
    ) -> StoreResult<Vec<RemoteInstance>> {
        fetch_list(
            sqlx::query(
                "SELECT * FROM remote_instances
                 WHERE (?1 IS NULL OR backend = ?1) AND (?2 = 0 OR state <> 'closed')
                 ORDER BY started_at, id",
            )
            .bind(backend)
            .bind(i64::from(open_only)),
            &self.readers,
            remote_from,
        )
        .await
    }

    async fn update_remote_instance(&self, row: &RemoteInstance) -> StoreResult<bool> {
        let changed = execute(
            sqlx::query(
                "UPDATE remote_instances SET state = ?, asked_at = ?, pod_uid = ?, address = ?,
                    cert_fingerprint = ?, image_id = ?, trusted = ?, authority = ?,
                    exit_code = ?, exit_reason = ?, ended_at = ?, finish = ?, reason = ?
                 WHERE id = ? AND member_id = ? AND owner_epoch = ?",
            )
            .bind(row.state.as_str())
            .bind(row.asked_at)
            .bind(&row.pod_uid)
            .bind(&row.address)
            .bind(&row.cert_fingerprint)
            .bind(&row.image_id)
            .bind(row.trusted.join(","))
            .bind(&row.authority)
            .bind(row.exit_code)
            .bind(&row.exit_reason)
            .bind(row.ended_at)
            .bind(&row.finish)
            .bind(&row.reason)
            .bind(row.id.to_string())
            .bind(&row.member_id)
            .bind(row.owner_epoch),
            &self.writer,
        )
        .await?;
        Ok(changed > 0)
    }

    async fn take_remote_instance(
        &self,
        id: &InstanceId,
        member_id: &str,
        owner_name: &str,
        epoch: i64,
    ) -> StoreResult<Option<RemoteInstance>> {
        // One writer: the change and the read are one step.
        let mut tx = self.writer.begin().await.map_err(super::map_error)?;
        let changed = execute(
            sqlx::query(
                "UPDATE remote_instances SET member_id = ?, owner_name = ?, owner_epoch = ?
                 WHERE id = ? AND owner_epoch < ? AND state <> 'closed'",
            )
            .bind(member_id)
            .bind(owner_name)
            .bind(epoch)
            .bind(id.to_string())
            .bind(epoch),
            &mut *tx,
        )
        .await?;
        let row = if changed > 0 {
            fetch_opt(
                sqlx::query("SELECT * FROM remote_instances WHERE id = ?").bind(id.to_string()),
                &mut *tx,
                remote_from,
            )
            .await?
        } else {
            None
        };
        tx.commit().await.map_err(super::map_error)?;
        Ok(row)
    }

    async fn highest_remote_epoch(&self) -> StoreResult<i64> {
        let highest: Option<i64> =
            sqlx::query_scalar("SELECT MAX(owner_epoch) FROM remote_instances")
                .fetch_one(&self.readers)
                .await
                .map_err(super::map_error)?;
        Ok(highest.unwrap_or(0))
    }

    async fn delete_ended_remote_instances(&self, ended_before: Millis) -> StoreResult<u64> {
        execute(
            sqlx::query(
                "DELETE FROM remote_instances
                 WHERE state = 'closed' AND ended_at IS NOT NULL AND ended_at < ?",
            )
            .bind(ended_before),
            &self.writer,
        )
        .await
    }

    async fn set_member_pod(&self, row: &MemberPod) -> StoreResult<()> {
        execute(
            sqlx::query(
                "INSERT INTO member_pods (member_id, namespace, pod_name, pod_uid)
                 VALUES (?, ?, ?, ?)
                 ON CONFLICT (member_id) DO UPDATE SET namespace = excluded.namespace,
                    pod_name = excluded.pod_name, pod_uid = excluded.pod_uid",
            )
            .bind(&row.member_id)
            .bind(&row.namespace)
            .bind(&row.pod_name)
            .bind(&row.pod_uid),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn member_pod(&self, member_id: &str) -> StoreResult<Option<MemberPod>> {
        fetch_opt(
            sqlx::query("SELECT * FROM member_pods WHERE member_id = ?").bind(member_id),
            &self.readers,
            member_pod_from,
        )
        .await
    }
}
