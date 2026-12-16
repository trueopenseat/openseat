//! `remote_instances` and `member_pods` (stage 6, piece 6.1-B; §6, C32,
//! C33).

use super::tx::{End, Tx, TxResult};
use super::{PgStore, get, parsed, parsed_opt, sql, word};
use crate::model::{
    Inserted, MemberPod, Millis, RemoteChange, RemoteInstance, RemoteKind, RemoteState,
    RemoteSweep, Room,
};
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
        reason_detail: get(row, "reason_detail")?,
        sent_pod: get(row, "sent_pod")?,
    })
}

fn sweep_from(row: &PgRow) -> StoreResult<RemoteSweep> {
    let left: String = get(row, "left_pods")?;
    Ok(RemoteSweep {
        backend: get(row, "backend")?,
        clean_stop: get(row, "clean_stop")?,
        allowed: get(row, "allowed")?,
        left: left
            .split(',')
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .collect(),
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

/// Inserts `row` in `tx`; whether it was stored (`false`: the id is).
async fn insert_row(tx: &mut Tx<'_>, row: &RemoteInstance) -> TxResult<bool> {
    Ok(tx
        .execute(
            sql(
                "INSERT INTO remote_instances (id, backend, member_id, owner_name,
                    owner_epoch, kind, space_id, version_id, spec_hash, run_id,
                    bound_user_id, uid, nonce, state, started_at, asked_at, pod_uid,
                    address, cert_fingerprint, image_id, trusted, authority, exit_code,
                    exit_reason, ended_at, finish, reason, reason_detail, sent_pod)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14,
                    $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27,
                    $28, $29)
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
            .bind(&row.reason)
            .bind(&row.reason_detail)
            .bind(&row.sent_pod),
        )
        .await?
        > 0)
}

/// The space's row, shared (C37's first lock): a space that goes waits.
pub(crate) const SHARE_SPACE: &str = "SELECT 1 AS found FROM spaces WHERE id = $1 FOR SHARE";
/// The space's placement row, when there is one (C37's second lock):
/// none is made here.
const LOCK_PLACEMENT_IF_ANY: &str =
    "SELECT space_id FROM space_placement WHERE space_id = $1 FOR UPDATE";
/// The backend's record (C37's last lock), made if absent.
const PLACE_CAPACITY: &str = "INSERT INTO remote_capacity (backend) VALUES ($1)
    ON CONFLICT (backend) DO NOTHING";
pub(crate) const LOCK_CAPACITY: &str =
    "SELECT backend FROM remote_capacity WHERE backend = $1 FOR UPDATE";
/// The backend's open rows and their memory.
const COUNT_OPEN: &str = "SELECT count(*) AS n, COALESCE(sum(m.memory), 0)::bigint AS memory
    FROM remote_instances r LEFT JOIN remote_room m ON m.id = r.id
    WHERE r.backend = $1 AND r.state <> 'closed'";
const INSERT_ROOM: &str = "INSERT INTO remote_room (id, memory) VALUES ($1, $2)
    ON CONFLICT (id) DO NOTHING";

impl RemoteRepo for PgStore {
    async fn insert_remote_instance(&self, row: &RemoteInstance) -> StoreResult<bool> {
        // Kind R: an insert on the unique key.
        with_retry!(self, "insert_remote_instance", |tx| {
            let stored = insert_row(tx, row).await?;
            Ok(End::Commit(stored))
        })
    }

    async fn insert_counted_remote_instance(
        &self,
        row: &RemoteInstance,
        room: &Room,
    ) -> StoreResult<Inserted> {
        let space = row.space_id.to_string();
        let memory = i64::try_from(room.memory).unwrap_or(i64::MAX);
        with_retry!(self, "insert_counted_remote_instance", |tx| {
            // The one order of C37: space, placement row, backend record.
            tx.all(sql(SHARE_SPACE).bind(&space), |_| Ok(())).await?;
            tx.all(sql(LOCK_PLACEMENT_IF_ANY).bind(&space), |_| Ok(()))
                .await?;
            tx.execute(sql(PLACE_CAPACITY).bind(&row.backend)).await?;
            tx.all(sql(LOCK_CAPACITY).bind(&row.backend), |_| Ok(()))
                .await?;
            let (open, used) = tx
                .one(sql(COUNT_OPEN).bind(&row.backend), |r| {
                    Ok((get::<i64, _>(r, "n")?, get::<i64, _>(r, "memory")?))
                })
                .await?;
            let over_count = open >= i64::from(room.max_instances);
            let over_memory = room.max_memory.is_some_and(|max| {
                u64::try_from(used.max(0))
                    .unwrap_or(0)
                    .saturating_add(room.memory)
                    > max
            });
            if over_count || over_memory {
                return Ok(End::Rollback(Inserted::Full));
            }
            if !insert_row(tx, row).await? {
                return Ok(End::Rollback(Inserted::Exists));
            }
            tx.execute(sql(INSERT_ROOM).bind(row.id.to_string()).bind(memory))
                .await?;
            Ok(End::Commit(Inserted::Stored))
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
            // Every column but `sent_pod`, which no listing needs.
            sql(
                "SELECT id, backend, member_id, owner_name, owner_epoch, kind, space_id,
                    version_id, spec_hash, run_id, bound_user_id, uid, nonce, state, started_at,
                    asked_at, pod_uid, address, cert_fingerprint, image_id, trusted, authority,
                    exit_code, exit_reason, ended_at, finish, reason, reason_detail,
                    NULL::text AS sent_pod
                 FROM remote_instances
                 WHERE ($1::text IS NULL OR backend = $1) AND ($2::bigint = 0 OR state <> 'closed')
                 ORDER BY started_at, id",
            )
            .bind(backend.map(str::to_owned))
            .bind(i64::from(open_only)),
            remote_from,
        )
        .await
    }

    async fn change_remote_instance(
        &self,
        id: &InstanceId,
        member_id: &str,
        epoch: i64,
        change: &RemoteChange,
    ) -> StoreResult<bool> {
        // Kind R: one statement whose condition is on the row it changes.
        // One statement for each change: its own columns, and its own
        // condition beside the holder's, the epoch's and "not closed".
        with_retry!(self, "change_remote_instance", |tx| {
            let query = match change {
                RemoteChange::Asked { at } => sql("UPDATE remote_instances SET asked_at = $1
                     WHERE state = 'creating' AND asked_at IS NULL AND
                       id = $2 AND member_id = $3 AND owner_epoch = $4 AND state <> 'closed'")
                .bind(*at),
                RemoteChange::Pod { uid, address } => sql(
                    "UPDATE remote_instances SET pod_uid = COALESCE(pod_uid, $1),
                        address = COALESCE($2, address)
                     WHERE (pod_uid IS NULL OR $1::text IS NULL OR pod_uid = $1) AND
                       id = $3 AND member_id = $4 AND owner_epoch = $5 AND state <> 'closed'",
                )
                .bind(uid)
                .bind(address),
                RemoteChange::Accepted {
                    fingerprint,
                    authority,
                    address,
                } => sql(
                    "UPDATE remote_instances SET cert_fingerprint = $1, authority = $2,
                        address = $3,
                        state = CASE WHEN state = 'creating' THEN 'starting' ELSE state END
                     WHERE (cert_fingerprint IS NULL OR cert_fingerprint = $1) AND
                       id = $4 AND member_id = $5 AND owner_epoch = $6 AND state <> 'closed'",
                )
                .bind(fingerprint)
                .bind(authority)
                .bind(address),
                RemoteChange::Ready => sql(
                    "UPDATE remote_instances SET state = 'ready' WHERE state = 'starting' AND
                       id = $1 AND member_id = $2 AND owner_epoch = $3 AND state <> 'closed'",
                ),
                RemoteChange::Trusted { trusted } => sql("UPDATE remote_instances SET trusted = $1
                     WHERE id = $2 AND member_id = $3 AND owner_epoch = $4 AND state <> 'closed'")
                .bind(trusted.join(",")),
                RemoteChange::Exit { code, reason } => sql(
                    "UPDATE remote_instances SET exit_code = $1, exit_reason = $2
                     WHERE exit_code IS NULL AND
                       id = $3 AND member_id = $4 AND owner_epoch = $5 AND state <> 'closed'",
                )
                .bind(*code)
                .bind(reason),
                RemoteChange::Finished { result } => sql("UPDATE remote_instances SET finish = $1
                     WHERE finish IS NULL AND
                       id = $2 AND member_id = $3 AND owner_epoch = $4 AND state <> 'closed'")
                .bind(result),
                RemoteChange::Stopping { reason, detail } => {
                    sql("UPDATE remote_instances SET state = 'stopping',
                        reason = COALESCE($1, reason),
                        reason_detail = CASE WHEN $1::text IS NULL THEN reason_detail ELSE $2 END
                     WHERE state <> 'stopping' AND
                       id = $3 AND member_id = $4 AND owner_epoch = $5 AND state <> 'closed'")
                    .bind(reason)
                    .bind(detail)
                }
                RemoteChange::Closed {
                    reason,
                    detail,
                    at,
                    exit_code,
                    exit_reason,
                } => sql(
                    "UPDATE remote_instances SET state = 'closed', reason = COALESCE(reason, $1),
                        reason_detail = CASE WHEN reason IS NULL THEN $2 ELSE reason_detail END,
                        ended_at = $3, exit_code = COALESCE(exit_code, $4),
                        exit_reason = COALESCE(exit_reason, $5)
                     WHERE id = $6 AND member_id = $7 AND owner_epoch = $8 AND state <> 'closed'",
                )
                .bind(reason)
                .bind(detail)
                .bind(*at)
                .bind(*exit_code)
                .bind(exit_reason),
            };
            let changed = tx
                .execute(query.bind(id.to_string()).bind(member_id).bind(epoch))
                .await?
                > 0;
            Ok(End::Commit(changed))
        })
    }

    async fn take_remote_instance(
        &self,
        id: &InstanceId,
        from: (&str, i64),
        member_id: &str,
        owner_name: &str,
        epoch: i64,
    ) -> StoreResult<Option<RemoteInstance>> {
        // Kind R: one statement; the holder read and the stored epoch
        // decide.
        with_retry!(self, "take_remote_instance", |tx| {
            let taken = tx
                .optional(
                    sql(
                        "UPDATE remote_instances SET member_id = $1, owner_name = $2,
                            owner_epoch = $3
                         WHERE id = $4 AND owner_epoch < $3 AND state <> 'closed'
                           AND member_id = $5 AND owner_epoch = $6
                         RETURNING *",
                    )
                    .bind(member_id)
                    .bind(owner_name)
                    .bind(epoch)
                    .bind(id.to_string())
                    .bind(from.0)
                    .bind(from.1),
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
            // What a closed row was counted with counts no more (C37).
            tx.execute(sql(
                "DELETE FROM remote_room WHERE NOT EXISTS (SELECT 1
                    FROM remote_instances r WHERE r.id = remote_room.id AND r.state <> 'closed')",
            ))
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

    async fn remote_sweep(&self, backend: &str) -> StoreResult<Option<RemoteSweep>> {
        self.fetch_opt(
            sql("SELECT * FROM remote_sweeps WHERE backend = $1").bind(backend),
            sweep_from,
        )
        .await
    }

    async fn set_remote_sweep(&self, row: &RemoteSweep) -> StoreResult<()> {
        with_retry!(self, "set_remote_sweep", |tx| {
            tx.execute(
                sql(
                    "INSERT INTO remote_sweeps (backend, clean_stop, allowed, left_pods)
                     VALUES ($1, $2, $3, $4)
                     ON CONFLICT (backend) DO UPDATE SET clean_stop = EXCLUDED.clean_stop,
                        allowed = EXCLUDED.allowed, left_pods = EXCLUDED.left_pods",
                )
                .bind(&row.backend)
                .bind(&row.clean_stop)
                .bind(&row.allowed)
                .bind(row.left.join(",")),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }
}
