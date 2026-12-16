//! `remote_instances` and `member_pods` (stage 6, piece 6.1-B; §6, C32,
//! C33).

use super::{SqliteStore, execute, fetch_list, fetch_opt, get, parsed, parsed_opt, word};
use crate::model::{
    Inserted, MemberPod, Millis, RemoteChange, RemoteInstance, RemoteKind, RemoteState,
    RemoteSweep, Room,
};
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
        reason_detail: get(row, "reason_detail")?,
        sent_pod: get(row, "sent_pod")?,
    })
}

fn sweep_from(row: &SqliteRow) -> StoreResult<RemoteSweep> {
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

fn member_pod_from(row: &SqliteRow) -> StoreResult<MemberPod> {
    Ok(MemberPod {
        member_id: get(row, "member_id")?,
        namespace: get(row, "namespace")?,
        pod_name: get(row, "pod_name")?,
        pod_uid: get(row, "pod_uid")?,
    })
}

/// The statement that inserts `row`, as is.
fn insert_query(row: &RemoteInstance) -> super::Query<'_> {
    sqlx::query(
        "INSERT INTO remote_instances (id, backend, member_id, owner_name, owner_epoch,
            kind, space_id, version_id, spec_hash, run_id, bound_user_id, uid, nonce,
            state, started_at, asked_at, pod_uid, address, cert_fingerprint, image_id,
            trusted, authority, exit_code, exit_reason, ended_at, finish, reason,
            reason_detail, sent_pod)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
            ?, ?, ?, ?, ?, ?)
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
    .bind(&row.sent_pod)
}

impl RemoteRepo for SqliteStore {
    async fn insert_remote_instance(&self, row: &RemoteInstance) -> StoreResult<bool> {
        let stored = execute(insert_query(row), &self.writer).await?;
        Ok(stored > 0)
    }

    async fn insert_counted_remote_instance(
        &self,
        row: &RemoteInstance,
        room: &Room,
    ) -> StoreResult<Inserted> {
        // One writer: the count and the insert are one step. SQLite relies
        // on its single writer, not on the lock order PostgreSQL takes
        // (space, placement, backend; C37): nothing else writes meanwhile.
        let mut tx = self.writer.begin().await.map_err(super::map_error)?;
        let (open, used): (i64, i64) = sqlx::query_as(
            "SELECT count(*), COALESCE(sum(m.memory), 0)
             FROM remote_instances r LEFT JOIN remote_room m ON m.id = r.id
             WHERE r.backend = ? AND r.state <> 'closed'",
        )
        .bind(&row.backend)
        .fetch_one(&mut *tx)
        .await
        .map_err(super::map_error)?;
        let over_count = open >= i64::from(room.max_instances);
        let over_memory = room.max_memory.is_some_and(|max| {
            u64::try_from(used.max(0))
                .unwrap_or(0)
                .saturating_add(room.memory)
                > max
        });
        if over_count || over_memory {
            return Ok(Inserted::Full);
        }
        if execute(insert_query(row), &mut *tx).await? == 0 {
            return Ok(Inserted::Exists);
        }
        execute(
            sqlx::query(
                "INSERT INTO remote_room (id, memory) VALUES (?, ?) ON CONFLICT (id) DO NOTHING",
            )
            .bind(row.id.to_string())
            .bind(i64::try_from(room.memory).unwrap_or(i64::MAX)),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(super::map_error)?;
        Ok(Inserted::Stored)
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
                // Every column but `sent_pod`, which no listing needs.
                "SELECT id, backend, member_id, owner_name, owner_epoch, kind, space_id,
                    version_id, spec_hash, run_id, bound_user_id, uid, nonce, state, started_at,
                    asked_at, pod_uid, address, cert_fingerprint, image_id, trusted, authority,
                    exit_code, exit_reason, ended_at, finish, reason, reason_detail,
                    NULL AS sent_pod
                 FROM remote_instances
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

    async fn change_remote_instance(
        &self,
        id: &InstanceId,
        member_id: &str,
        epoch: i64,
        change: &RemoteChange,
    ) -> StoreResult<bool> {
        // One statement for each change: its own columns, and its own
        // condition beside the holder's, the epoch's and "not closed".
        let query = match change {
            RemoteChange::Asked { at } => sqlx::query(
                "UPDATE remote_instances SET asked_at = ?
                 WHERE state = 'creating' AND asked_at IS NULL AND
                   id = ? AND member_id = ? AND owner_epoch = ? AND state <> 'closed'",
            )
            .bind(*at),
            RemoteChange::Pod { uid, address } => sqlx::query(
                "UPDATE remote_instances SET pod_uid = COALESCE(pod_uid, ?1),
                    address = COALESCE(?2, address)
                 WHERE (pod_uid IS NULL OR ?1 IS NULL OR pod_uid = ?1) AND
                   id = ?3 AND member_id = ?4 AND owner_epoch = ?5 AND state <> 'closed'",
            )
            .bind(uid)
            .bind(address),
            RemoteChange::Accepted {
                fingerprint,
                authority,
                address,
            } => sqlx::query(
                "UPDATE remote_instances SET cert_fingerprint = ?1, authority = ?2, address = ?3,
                    state = CASE WHEN state = 'creating' THEN 'starting' ELSE state END
                 WHERE (cert_fingerprint IS NULL OR cert_fingerprint = ?1) AND
                   id = ?4 AND member_id = ?5 AND owner_epoch = ?6 AND state <> 'closed'",
            )
            .bind(fingerprint)
            .bind(authority)
            .bind(address),
            RemoteChange::Ready => sqlx::query(
                "UPDATE remote_instances SET state = 'ready' WHERE state = 'starting' AND
                   id = ? AND member_id = ? AND owner_epoch = ? AND state <> 'closed'",
            ),
            RemoteChange::Trusted { trusted } => sqlx::query(
                "UPDATE remote_instances SET trusted = ?
                 WHERE id = ? AND member_id = ? AND owner_epoch = ? AND state <> 'closed'",
            )
            .bind(trusted.join(",")),
            RemoteChange::Exit { code, reason } => sqlx::query(
                "UPDATE remote_instances SET exit_code = ?, exit_reason = ?
                 WHERE exit_code IS NULL AND
                   id = ? AND member_id = ? AND owner_epoch = ? AND state <> 'closed'",
            )
            .bind(*code)
            .bind(reason),
            RemoteChange::Finished { result } => sqlx::query(
                "UPDATE remote_instances SET finish = ?
                 WHERE finish IS NULL AND
                   id = ? AND member_id = ? AND owner_epoch = ? AND state <> 'closed'",
            )
            .bind(result),
            RemoteChange::Stopping { reason, detail } => sqlx::query(
                "UPDATE remote_instances SET state = 'stopping', reason = COALESCE(?1, reason),
                    reason_detail = CASE WHEN ?1 IS NULL THEN reason_detail ELSE ?2 END
                 WHERE state <> 'stopping' AND
                   id = ?3 AND member_id = ?4 AND owner_epoch = ?5 AND state <> 'closed'",
            )
            .bind(reason)
            .bind(detail),
            RemoteChange::Closed {
                reason,
                detail,
                at,
                exit_code,
                exit_reason,
            } => sqlx::query(
                "UPDATE remote_instances SET state = 'closed', reason = COALESCE(reason, ?1),
                    reason_detail = CASE WHEN reason IS NULL THEN ?2 ELSE reason_detail END,
                    ended_at = ?3, exit_code = COALESCE(exit_code, ?4),
                    exit_reason = COALESCE(exit_reason, ?5)
                 WHERE id = ?6 AND member_id = ?7 AND owner_epoch = ?8 AND state <> 'closed'",
            )
            .bind(reason)
            .bind(detail)
            .bind(*at)
            .bind(*exit_code)
            .bind(exit_reason),
        };
        let changed = execute(
            query.bind(id.to_string()).bind(member_id).bind(epoch),
            &self.writer,
        )
        .await?;
        Ok(changed > 0)
    }

    async fn take_remote_instance(
        &self,
        id: &InstanceId,
        from: (&str, i64),
        member_id: &str,
        owner_name: &str,
        epoch: i64,
    ) -> StoreResult<Option<RemoteInstance>> {
        // One writer: the change and the read are one step.
        let mut tx = self.writer.begin().await.map_err(super::map_error)?;
        let changed = execute(
            sqlx::query(
                "UPDATE remote_instances SET member_id = ?, owner_name = ?, owner_epoch = ?
                 WHERE id = ? AND owner_epoch < ? AND state <> 'closed'
                   AND member_id = ? AND owner_epoch = ?",
            )
            .bind(member_id)
            .bind(owner_name)
            .bind(epoch)
            .bind(id.to_string())
            .bind(epoch)
            .bind(from.0)
            .bind(from.1),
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
        let gone = execute(
            sqlx::query(
                "DELETE FROM remote_instances
                 WHERE state = 'closed' AND ended_at IS NOT NULL AND ended_at < ?",
            )
            .bind(ended_before),
            &self.writer,
        )
        .await?;
        // What a closed row was counted with counts no more (C37).
        execute(
            sqlx::query(
                "DELETE FROM remote_room WHERE NOT EXISTS (SELECT 1 FROM remote_instances r
                 WHERE r.id = remote_room.id AND r.state <> 'closed')",
            ),
            &self.writer,
        )
        .await?;
        Ok(gone)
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

    async fn remote_sweep(&self, backend: &str) -> StoreResult<Option<RemoteSweep>> {
        fetch_opt(
            sqlx::query("SELECT * FROM remote_sweeps WHERE backend = ?").bind(backend),
            &self.readers,
            sweep_from,
        )
        .await
    }

    async fn set_remote_sweep(&self, row: &RemoteSweep) -> StoreResult<()> {
        execute(
            sqlx::query(
                "INSERT INTO remote_sweeps (backend, clean_stop, allowed, left_pods)
                 VALUES (?, ?, ?, ?)
                 ON CONFLICT (backend) DO UPDATE SET clean_stop = excluded.clean_stop,
                    allowed = excluded.allowed, left_pods = excluded.left_pods",
            )
            .bind(&row.backend)
            .bind(&row.clean_stop)
            .bind(&row.allowed)
            .bind(row.left.join(",")),
            &self.writer,
        )
        .await?;
        Ok(())
    }
}

/// What `check` reads of a database for a backend whose instances run
/// elsewhere (stage 6, piece 6.1-F): the installation's id, which its
/// probe pods carry as a label, and the open rows, whose user ids no
/// probe pod may take.
#[derive(Clone, Debug, Default)]
pub struct RemoteFacts {
    /// `None` in a database of a release before the installation had an
    /// id.
    pub installation: Option<String>,
    /// The open rows, without `sent_pod`.
    pub open: Vec<RemoteInstance>,
}

impl SqliteStore {
    /// The remote kind's facts of the database at `path`, read-only, also
    /// while a Hub runs on it: `None` when there is no database, `Err`
    /// with the reason when it cannot be read as it is. A table an older
    /// release left out reads as empty.
    pub async fn read_remote_facts(path: &std::path::Path) -> StoreResult<Option<RemoteFacts>> {
        use crate::repo::StoreError;
        if !path.is_file() {
            return Ok(None);
        }
        let options = super::options_for_check(path).map_err(StoreError::Unavailable)?;
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(super::map_error)?;
        let read = async {
            let has = |table: &'static str| {
                let pool = &pool;
                async move {
                    let found: i64 = sqlx::query_scalar(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
                    )
                    .bind(table)
                    .fetch_one(pool)
                    .await
                    .map_err(super::map_error)?;
                    StoreResult::Ok(found > 0)
                }
            };
            let mut facts = RemoteFacts::default();
            if has("installation").await? {
                facts.installation = sqlx::query_scalar("SELECT id FROM installation")
                    .fetch_optional(&pool)
                    .await
                    .map_err(super::map_error)?;
            }
            if has("remote_instances").await? {
                facts.open = fetch_list(
                    sqlx::query(
                        "SELECT id, backend, member_id, owner_name, owner_epoch, kind, space_id,
                            version_id, spec_hash, run_id, bound_user_id, uid, nonce, state,
                            started_at, asked_at, pod_uid, address, cert_fingerprint, image_id,
                            trusted, authority, exit_code, exit_reason, ended_at, finish, reason,
                            reason_detail, NULL AS sent_pod
                         FROM remote_instances WHERE state <> 'closed'
                         ORDER BY started_at, id",
                    ),
                    &pool,
                    remote_from,
                )
                .await?;
            }
            Ok(Some(facts))
        }
        .await;
        super::close_pool(&pool).await;
        read
    }
}
