//! `remote_instances` and `member_pods` (stage 6, piece 6.1-B; §6, C32,
//! C33).

use super::tx::End;
use super::{PgStore, get, parsed, parsed_opt, sql, word};
use crate::model::{MemberPod, Millis, RemoteInstance, RemoteKind, RemoteState};
use crate::repo::{RemoteRepo, StoreResult};
use openseat_types::id::InstanceId;
use sqlx::postgres::PgRow;

fn remote_from(row: &PgRow) -> StoreResult<RemoteInstance> {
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

fn member_pod_from(row: &PgRow) -> StoreResult<MemberPod> {
    Ok(MemberPod {
        member_id: get(row, "member_id")?,
        namespace: get(row, "namespace")?,
        pod_name: get(row, "pod_name")?,
        pod_uid: get(row, "pod_uid")?,
    })
}

fn highest_from(row: &PgRow) -> StoreResult<i64> {
    get(row, "highest")
}

impl RemoteRepo for PgStore {
    async fn insert_remote_instance(&self, row: &RemoteInstance) -> StoreResult<bool> {
        // Kind R: an insert on the unique key.
        with_retry!(self, "insert_remote_instance", |tx| {
            let stored = tx
                .execute(
                    sql(
                        "INSERT INTO remote_instances (id, backend, member_id, owner_name,
                            owner_epoch, kind, space_id, version_id, spec_hash, run_id,
                            bound_user_id, uid, nonce, state, started_at, asked_at, pod_uid,
                            address, cert_fingerprint, image_id, trusted, authority, exit_code,
                            exit_reason, ended_at, finish, reason)
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14,
                            $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27)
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
                )
                .await?
                > 0;
            Ok(End::Commit(stored))
        })
    }

    async fn remote_instance(&self, id: &InstanceId) -> StoreResult<Option<RemoteInstance>> {
        self.fetch_opt(
            sql("SELECT * FROM remote_instances WHERE id = $1").bind(id.to_string()),
            remote_from,
        )
        .await
    }

    async fn remote_instances(
        &self,
        backend: Option<&str>,
        open_only: bool,
    ) -> StoreResult<Vec<RemoteInstance>> {
        self.fetch_list(
            sql("SELECT * FROM remote_instances
                 WHERE ($1::text IS NULL OR backend = $1) AND ($2::bigint = 0 OR state <> 'closed')
                 ORDER BY started_at, id")
            .bind(backend.map(str::to_owned))
            .bind(i64::from(open_only)),
            remote_from,
        )
        .await
    }

    async fn update_remote_instance(&self, row: &RemoteInstance) -> StoreResult<bool> {
        // Kind R: one statement whose condition is on the row it changes.
        with_retry!(self, "update_remote_instance", |tx| {
            let changed = tx
                .execute(
                    sql(
                        "UPDATE remote_instances SET state = $1, asked_at = $2, pod_uid = $3,
                            address = $4, cert_fingerprint = $5, image_id = $6, trusted = $7,
                            authority = $8, exit_code = $9, exit_reason = $10, ended_at = $11,
                            finish = $12, reason = $13
                         WHERE id = $14 AND member_id = $15 AND owner_epoch = $16",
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
                )
                .await?
                > 0;
            Ok(End::Commit(changed))
        })
    }

    async fn take_remote_instance(
        &self,
        id: &InstanceId,
        member_id: &str,
        owner_name: &str,
        epoch: i64,
    ) -> StoreResult<Option<RemoteInstance>> {
        // Kind R: one statement; the stored epoch decides.
        with_retry!(self, "take_remote_instance", |tx| {
            let taken = tx
                .optional(
                    sql(
                        "UPDATE remote_instances SET member_id = $1, owner_name = $2,
                            owner_epoch = $3
                         WHERE id = $4 AND owner_epoch < $3 AND state <> 'closed'
                         RETURNING *",
                    )
                    .bind(member_id)
                    .bind(owner_name)
                    .bind(epoch)
                    .bind(id.to_string()),
                    remote_from,
                )
                .await?;
            Ok(End::Commit(taken))
        })
    }

    async fn highest_remote_epoch(&self) -> StoreResult<i64> {
        self.fetch_one(
            sql("SELECT COALESCE(MAX(owner_epoch), 0)::bigint AS highest FROM remote_instances"),
            highest_from,
        )
        .await
    }

    async fn delete_ended_remote_instances(&self, ended_before: Millis) -> StoreResult<u64> {
        with_retry!(self, "delete_ended_remote_instances", |tx| {
            let gone = tx
                .execute(
                    sql("DELETE FROM remote_instances
                         WHERE state = 'closed' AND ended_at IS NOT NULL AND ended_at < $1")
                    .bind(ended_before),
                )
                .await?;
            Ok(End::Commit(gone))
        })
    }

    async fn set_member_pod(&self, row: &MemberPod) -> StoreResult<()> {
        with_retry!(self, "set_member_pod", |tx| {
            tx.execute(
                sql(
                    "INSERT INTO member_pods (member_id, namespace, pod_name, pod_uid)
                     VALUES ($1, $2, $3, $4)
                     ON CONFLICT (member_id) DO UPDATE SET namespace = EXCLUDED.namespace,
                        pod_name = EXCLUDED.pod_name, pod_uid = EXCLUDED.pod_uid",
                )
                .bind(&row.member_id)
                .bind(&row.namespace)
                .bind(&row.pod_name)
                .bind(&row.pod_uid),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn member_pod(&self, member_id: &str) -> StoreResult<Option<MemberPod>> {
        self.fetch_opt(
            sql("SELECT * FROM member_pods WHERE member_id = $1").bind(member_id),
            member_pod_from,
        )
        .await
    }
}
