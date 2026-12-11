//! `providers` and `device_codes`.

use super::tx::{End, Tx, TxResult};
use super::{PgStore, Query, get, json, parsed, parsed_opt, repeated_insert, sql, word};
use crate::model::{
    DeviceCode, DeviceCodeId, DeviceCodeState, DevicePoll, DeviceStart, DeviceStartLimit,
    IdentityId, Millis, ProviderRecord,
};
use crate::repo::{ProviderRepo, StoreError, StoreResult};
use openseat_types::id::UserId;
use sqlx::postgres::PgRow;

/// The first statement of `record_provider` (kind R): the unique key on
/// the provider's id decides.
pub(crate) const RECORD_PROVIDER: &str = "INSERT INTO providers (id, created_at, provider_id,
        issuer)
    VALUES ($1, $2, $3, $4)
    ON CONFLICT (provider_id) DO NOTHING";

/// The guard of `poll_device_code`: the code's row (kind O).
pub(crate) const LOCK_DEVICE_CODE: &str =
    "SELECT 1 FROM device_codes WHERE device_code_hash = $1 FOR NO KEY UPDATE";

/// The statement that decides `decide_device_code` (kind R).
pub(crate) const DECIDE_DEVICE_CODE: &str = "UPDATE device_codes
    SET updated_at = $1, revision = revision + 1, state = $2, user_id = $3,
        scopes = COALESCE($4, scopes), decided_at = $1, signed_in_at = $5
    WHERE id = $6 AND state = 'pending' AND expires_at > $1
    RETURNING *";

/// The scope of the advisory guard of `start_device_code` (kind K): the
/// cap on everyone's pending codes, the widest of its three counts.
pub(crate) const DEVICE_CODES: (&str, &str) = ("device_codes", "");

const BY_DEVICE_CODE_HASH: &str = "SELECT * FROM device_codes WHERE device_code_hash = $1";

const STARTED_FROM_NET: &str = "SELECT COUNT(*) AS n FROM device_codes
    WHERE client_net = $1 AND created_at >= $2";

const PENDING_FROM_NET: &str = "SELECT COUNT(*) AS n FROM device_codes
    WHERE client_net = $1 AND state = 'pending' AND expires_at > $2";

/// The pending codes of one `client_prefix`: `$1` the prefix, `$2` now.
const PENDING_FROM_PREFIX: &str = "SELECT COUNT(*) AS n FROM device_codes
    WHERE client_prefix = $1 AND state = 'pending' AND expires_at > $2";

/// The pending codes of everyone: `$1` now.
const PENDING: &str =
    "SELECT COUNT(*) AS n FROM device_codes WHERE state = 'pending' AND expires_at > $1";

/// Expires the oldest pending code of the `client_prefix` with the most
/// pending codes, and of those the one with the oldest code: `$1` now.
const EVICT: &str = "UPDATE device_codes
    SET updated_at = $1, revision = revision + 1, expires_at = $1
    WHERE id = (
        SELECT id FROM device_codes
        WHERE state = 'pending' AND expires_at > $1 AND client_prefix = (
            SELECT client_prefix FROM device_codes
            WHERE state = 'pending' AND expires_at > $1
            GROUP BY client_prefix
            ORDER BY COUNT(*) DESC, MIN(created_at), client_prefix
            LIMIT 1)
        ORDER BY created_at, id
        LIMIT 1)";

fn record_from(row: &PgRow) -> StoreResult<ProviderRecord> {
    Ok(ProviderRecord {
        created_at: get(row, "created_at")?,
        provider_id: get(row, "provider_id")?,
        issuer: get(row, "issuer")?,
    })
}

fn device_code_from(row: &PgRow) -> StoreResult<DeviceCode> {
    Ok(DeviceCode {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        device_code_hash: get(row, "device_code_hash")?,
        user_code_hash: get(row, "user_code_hash")?,
        label: get(row, "label")?,
        client_addr: parsed(row, "client_addr")?,
        client_net: get(row, "client_net")?,
        client_prefix: get(row, "client_prefix")?,
        scopes: json(row, "scopes")?,
        user_id: parsed_opt(row, "user_id")?,
        state: word(row, "state", DeviceCodeState::parse)?,
        last_polled_at: get(row, "last_polled_at")?,
        expires_at: get(row, "expires_at")?,
        decided_at: get(row, "decided_at")?,
        fresh: get(row, "fresh")?,
        signed_in_at: get(row, "signed_in_at")?,
    })
}

fn count_from(row: &PgRow) -> StoreResult<u64> {
    let n: i64 = get(row, "n")?;
    Ok(u64::try_from(n).unwrap_or(u64::MAX))
}

fn scopes_text(scopes: &[String]) -> String {
    serde_json::to_string(scopes).expect("scopes serialise to JSON")
}

fn insert_device_code_query(code: &DeviceCode) -> Query<'static> {
    sql(
        "INSERT INTO device_codes (id, created_at, updated_at, revision,
            device_code_hash, user_code_hash, label, client_addr, client_net, client_prefix,
            scopes, user_id, state, last_polled_at, expires_at, decided_at, fresh, signed_in_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17,
            $18)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(code.id.to_string())
    .bind(code.created_at)
    .bind(code.updated_at)
    .bind(code.revision)
    .bind(code.device_code_hash.clone())
    .bind(code.user_code_hash.clone())
    .bind(code.label.clone())
    .bind(code.client_addr.to_string())
    .bind(code.client_net.clone())
    .bind(code.client_prefix.clone())
    .bind(scopes_text(&code.scopes))
    .bind(code.user_id.map(|u| u.to_string()))
    .bind(code.state.as_str())
    .bind(code.last_polled_at)
    .bind(code.expires_at)
    .bind(code.decided_at)
    .bind(code.fresh)
    .bind(code.signed_in_at)
}

async fn device_code_in(tx: &mut Tx<'_>, id: DeviceCodeId) -> TxResult<Option<DeviceCode>> {
    tx.optional(
        sql("SELECT * FROM device_codes WHERE id = $1").bind(id.to_string()),
        device_code_from,
    )
    .await
}

impl ProviderRepo for PgStore {
    async fn provider_record(&self, provider_id: &str) -> StoreResult<Option<ProviderRecord>> {
        self.fetch_opt(
            sql("SELECT * FROM providers WHERE provider_id = $1").bind(provider_id),
            record_from,
        )
        .await
    }

    async fn record_provider(
        &self,
        provider_id: &str,
        issuer: &str,
        now: Millis,
    ) -> StoreResult<ProviderRecord> {
        with_retry!(self, "record_provider", |tx| {
            tx.execute(
                sql(RECORD_PROVIDER)
                    // Any unique text serves as the row's id; a record is
                    // found by its provider id.
                    .bind(IdentityId::new().to_string())
                    .bind(now)
                    .bind(provider_id)
                    .bind(issuer),
            )
            .await?;
            // The insert waited for any other that holds the key, so the
            // row is there, and the same for every caller.
            let record = tx
                .one(
                    sql("SELECT * FROM providers WHERE provider_id = $1").bind(provider_id),
                    record_from,
                )
                .await?;
            Ok(End::Commit(record))
        })
    }

    async fn list_provider_records(&self) -> StoreResult<Vec<ProviderRecord>> {
        self.fetch_list(
            sql("SELECT * FROM providers ORDER BY provider_id"),
            record_from,
        )
        .await
    }

    async fn insert_device_code(&self, code: &DeviceCode) -> StoreResult<()> {
        with_retry!(self, "insert_device_code", |tx| {
            if tx.execute(insert_device_code_query(code)).await? == 0 {
                let stored = device_code_in(tx, code.id).await?;
                return Ok(End::Commit(repeated_insert(stored, code)));
            }
            Ok(End::Commit(Ok(())))
        })?
    }

    async fn start_device_code(
        &self,
        code: &DeviceCode,
        now: Millis,
        limit: DeviceStartLimit,
    ) -> StoreResult<DeviceStart> {
        with_retry!(self, "start_device_code", |tx| {
            // No row owns the counts: every start takes the key of the
            // widest, everyone's pending codes, so that the counts and the
            // insert are one step for every other start.
            tx.guard_keys(&[DEVICE_CODES]).await?;
            let from_net = tx
                .one(
                    sql(STARTED_FROM_NET)
                        .bind(&code.client_net)
                        .bind(limit.since),
                    count_from,
                )
                .await?;
            if from_net >= limit.max_from_net {
                return Ok(End::Rollback(DeviceStart::TooManyFromNet));
            }
            let pending_from_net = tx
                .one(
                    sql(PENDING_FROM_NET).bind(&code.client_net).bind(now),
                    count_from,
                )
                .await?;
            if pending_from_net >= limit.max_pending_from_net {
                return Ok(End::Rollback(DeviceStart::TooManyFromNet));
            }
            let pending_from_prefix = tx
                .one(
                    sql(PENDING_FROM_PREFIX).bind(&code.client_prefix).bind(now),
                    count_from,
                )
                .await?;
            if pending_from_prefix >= limit.max_pending_from_prefix {
                return Ok(End::Rollback(DeviceStart::TooManyFromNet));
            }
            let pending = tx.one(sql(PENDING).bind(now), count_from).await?;
            // Room for one more. Normally one code goes; more only when the
            // limit was lowered.
            let over = pending.saturating_add(1).saturating_sub(limit.max_pending);
            if over > 0 && !limit.may_evict {
                return Ok(End::Rollback(DeviceStart::Busy));
            }
            let mut evicted = 0;
            for _ in 0..over {
                let changed = tx.execute(sql(EVICT).bind(now)).await?;
                if changed == 0 {
                    break;
                }
                evicted += changed;
            }
            if tx.execute(insert_device_code_query(code)).await? == 0 {
                // The id is new for every start; a row under it is not this
                // one.
                return Err(StoreError::NameTaken.into());
            }
            Ok(End::Commit(DeviceStart::Stored { evicted }))
        })
    }

    async fn device_code(&self, id: DeviceCodeId) -> StoreResult<Option<DeviceCode>> {
        self.fetch_opt(
            sql("SELECT * FROM device_codes WHERE id = $1").bind(id.to_string()),
            device_code_from,
        )
        .await
    }

    async fn device_code_by_user_code(
        &self,
        user_code_hash: &str,
    ) -> StoreResult<Option<DeviceCode>> {
        self.fetch_opt(
            sql("SELECT * FROM device_codes WHERE user_code_hash = $1").bind(user_code_hash),
            device_code_from,
        )
        .await
    }

    async fn decide_device_code(
        &self,
        id: DeviceCodeId,
        user: UserId,
        approved_scopes: Option<&[String]>,
        signed_in_at: Option<Millis>,
        now: Millis,
    ) -> StoreResult<Option<DeviceCode>> {
        let state = match approved_scopes {
            Some(_) => DeviceCodeState::Approved,
            None => DeviceCodeState::Denied,
        };
        let scopes = approved_scopes.map(scopes_text);
        // One statement on the row: of several callers, one finds it
        // pending; the others wait for it and then find it decided.
        with_retry!(self, "decide_device_code", |tx| {
            let decided = tx
                .optional(
                    sql(DECIDE_DEVICE_CODE)
                        .bind(now)
                        .bind(state.as_str())
                        .bind(user.to_string())
                        .bind(&scopes)
                        .bind(approved_scopes.and(signed_in_at))
                        .bind(id.to_string()),
                    device_code_from,
                )
                .await?;
            Ok(End::Commit(decided))
        })
    }

    async fn poll_device_code(
        &self,
        device_code_hash: &str,
        now: Millis,
        min_interval: Millis,
    ) -> StoreResult<DevicePoll> {
        // Anyone can poll with any text. A poll that changes nothing takes
        // no lock: only a code that exists, is not used up and has not
        // expired is polled in earnest.
        let seen = self
            .fetch_opt(
                sql(BY_DEVICE_CODE_HASH).bind(device_code_hash),
                device_code_from,
            )
            .await?;
        match seen {
            None => return Ok(DevicePoll::Unknown),
            Some(code) if code.state == DeviceCodeState::Used => return Ok(DevicePoll::Unknown),
            Some(code) if code.expires_at <= now => return Ok(DevicePoll::Expired),
            Some(_) => {}
        }
        with_retry!(self, "poll_device_code", |tx| {
            // The code owns the decision: of many polls at once, one sees
            // it approved and uses it.
            tx.guard_row(sql(LOCK_DEVICE_CODE).bind(device_code_hash))
                .await?;
            let Some(code) = tx
                .optional(
                    sql(BY_DEVICE_CODE_HASH).bind(device_code_hash),
                    device_code_from,
                )
                .await?
            else {
                return Ok(End::Rollback(DevicePoll::Unknown));
            };
            if code.state == DeviceCodeState::Used {
                return Ok(End::Rollback(DevicePoll::Unknown));
            }
            if code.expires_at <= now {
                return Ok(End::Rollback(DevicePoll::Expired));
            }
            let too_soon = code
                .last_polled_at
                .is_some_and(|last| now.saturating_sub(last) < min_interval);
            let granted = !too_soon && code.state == DeviceCodeState::Approved;
            let state = if granted {
                DeviceCodeState::Used
            } else {
                code.state
            };
            tx.execute(
                sql("UPDATE device_codes
                     SET updated_at = $1, revision = revision + 1, state = $2,
                         last_polled_at = $1
                     WHERE id = $3")
                .bind(now)
                .bind(state.as_str())
                .bind(code.id.to_string()),
            )
            .await?;
            Ok(End::Commit(if too_soon {
                DevicePoll::TooSoon
            } else {
                match code.state {
                    DeviceCodeState::Pending => DevicePoll::Pending,
                    DeviceCodeState::Denied => DevicePoll::Denied,
                    DeviceCodeState::Approved => DevicePoll::Granted(Box::new(DeviceCode {
                        updated_at: now,
                        revision: code.revision + 1,
                        state: DeviceCodeState::Used,
                        last_polled_at: Some(now),
                        ..code
                    })),
                    DeviceCodeState::Used => DevicePoll::Unknown,
                }
            }))
        })
    }

    async fn delete_approved_device_codes_of_user(&self, user: UserId) -> StoreResult<u64> {
        with_retry!(self, "delete_approved_device_codes_of_user", |tx| {
            let n = tx
                .execute(
                    sql("DELETE FROM device_codes WHERE user_id = $1 AND state = 'approved'")
                        .bind(user.to_string()),
                )
                .await?;
            Ok(End::Commit(n))
        })
    }

    async fn delete_expired_device_codes(&self, now: Millis) -> StoreResult<u64> {
        with_retry!(self, "delete_expired_device_codes", |tx| {
            let n = tx
                .execute(sql("DELETE FROM device_codes WHERE expires_at <= $1").bind(now))
                .await?;
            Ok(End::Commit(n))
        })
    }
}
