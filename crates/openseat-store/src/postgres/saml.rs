//! `saml_requests` and `saml_assertions`: sign-ins through SAML providers.

use super::tx::End;
use super::{PgStore, get, sessions, sql};
use crate::model::{Millis, SamlCaps, SamlFinish, SamlRequest, Session};
use crate::repo::{SamlRepo, StoreError, StoreResult};
use sqlx::postgres::PgRow;

/// The scope of the advisory guard of `insert_saml_request` (kind K): the
/// cap on everyone's waiting sign-ins, the widest of its three.
pub(crate) const SAML_REQUESTS: (&str, &str) = ("saml_requests", "");

/// The first statement of `count_saml_refusal` (kind R): it locks the row.
pub(crate) const COUNT_REFUSAL: &str =
    "UPDATE saml_requests SET refusals = refusals + 1 WHERE key = $1";

/// The first statement of `finish_saml_sign_in` (kind R): the assertion's
/// unique key decides. A record whose time is over no longer counts: an
/// assertion that old is refused before it gets here.
pub(crate) const RECORD_ASSERTION: &str =
    "INSERT INTO saml_assertions (provider_id, assertion_id, expires_at)
     VALUES ($1, $2, $3)
     ON CONFLICT (provider_id, assertion_id) DO UPDATE SET expires_at = $3
     WHERE saml_assertions.expires_at <= $4";

fn request_from(row: &PgRow) -> StoreResult<SamlRequest> {
    Ok(SamlRequest {
        key: get(row, "key")?,
        provider_id: get(row, "provider_id")?,
        nonce_hash: get(row, "nonce_hash")?,
        request_id: get(row, "request_id")?,
        tracker: get(row, "tracker")?,
        return_to: get(row, "return_to")?,
        fresh: get(row, "fresh")?,
        reauth_device: get(row, "reauth_device")?,
        reauth_user: get(row, "reauth_user")?,
        client_net: get(row, "client_net")?,
        client_prefix: get(row, "client_prefix")?,
        created_at: get(row, "created_at")?,
        expires_at: get(row, "expires_at")?,
    })
}

fn count_from(row: &PgRow) -> StoreResult<i64> {
    get(row, "n")
}

/// The unexpired waiting sign-ins of one `client_net`: `$1` the address,
/// `$2` now.
const WAITING_OF_NET: &str = "SELECT COUNT(*) AS n FROM saml_requests
     WHERE client_net = $1 AND expires_at > $2";

/// The unexpired waiting sign-ins of one `client_prefix`: `$1` the
/// network, `$2` now.
const WAITING_OF_PREFIX: &str = "SELECT COUNT(*) AS n FROM saml_requests
     WHERE client_prefix = $1 AND expires_at > $2";

/// The unexpired waiting sign-ins of everyone: `$1` now.
const WAITING: &str = "SELECT COUNT(*) AS n FROM saml_requests WHERE expires_at > $1";

/// Deletes the oldest unexpired waiting sign-in of one `client_net`: `$1`
/// the address, `$2` now.
const EVICT_OF_NET: &str = "DELETE FROM saml_requests WHERE key = (
        SELECT key FROM saml_requests
        WHERE client_net = $1 AND expires_at > $2
        ORDER BY created_at, key
        LIMIT 1)";

/// Deletes the oldest unexpired waiting sign-in of one `client_prefix`:
/// `$1` the network, `$2` now.
const EVICT_OF_PREFIX: &str = "DELETE FROM saml_requests WHERE key = (
        SELECT key FROM saml_requests
        WHERE client_prefix = $1 AND expires_at > $2
        ORDER BY created_at, key
        LIMIT 1)";

/// Deletes the oldest unexpired waiting sign-in of the `client_prefix`
/// with the most, and of those the one with the oldest: `$1` now.
const EVICT_OF_MOST: &str = "DELETE FROM saml_requests WHERE key = (
        SELECT key FROM saml_requests
        WHERE expires_at > $1 AND client_prefix = (
            SELECT client_prefix FROM saml_requests
            WHERE expires_at > $1
            GROUP BY client_prefix
            ORDER BY COUNT(*) DESC, MIN(created_at), client_prefix
            LIMIT 1)
        ORDER BY created_at, key
        LIMIT 1)";

/// How many rows over `max` a count of `count` is with one more.
fn over(count: i64, max: u32) -> u64 {
    u64::try_from(count)
        .unwrap_or(0)
        .saturating_add(1)
        .saturating_sub(u64::from(max))
}

impl SamlRepo for PgStore {
    async fn insert_saml_request(&self, request: &SamlRequest, caps: SamlCaps) -> StoreResult<u64> {
        let now = request.created_at;
        with_retry!(self, "insert_saml_request", |tx| {
            // No row owns the counts: every start takes the key of the
            // widest, so that the counts, the deletions and the insert are
            // one step for every other start.
            tx.guard_keys(&[SAML_REQUESTS]).await?;
            let mut evicted = 0;
            // Normally one row goes; more only when a cap was lowered.
            for (count, evict, scope, max) in [
                (
                    WAITING_OF_NET,
                    EVICT_OF_NET,
                    &request.client_net,
                    caps.per_net,
                ),
                (
                    WAITING_OF_PREFIX,
                    EVICT_OF_PREFIX,
                    &request.client_prefix,
                    caps.per_prefix,
                ),
            ] {
                let waiting = tx.one(sql(count).bind(scope).bind(now), count_from).await?;
                for _ in 0..over(waiting, max) {
                    let changed = tx.execute(sql(evict).bind(scope).bind(now)).await?;
                    if changed == 0 {
                        break;
                    }
                    evicted += changed;
                }
            }
            let waiting = tx.one(sql(WAITING).bind(now), count_from).await?;
            for _ in 0..over(waiting, caps.total) {
                let changed = tx.execute(sql(EVICT_OF_MOST).bind(now)).await?;
                if changed == 0 {
                    break;
                }
                evicted += changed;
            }
            let changed = tx
                .execute(
                    sql(
                        "INSERT INTO saml_requests (key, provider_id, nonce_hash, request_id,
                        tracker, return_to, fresh, reauth_device, reauth_user, client_net,
                        client_prefix, created_at, expires_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
                     ON CONFLICT (key) DO NOTHING",
                    )
                    .bind(&request.key)
                    .bind(&request.provider_id)
                    .bind(&request.nonce_hash)
                    .bind(&request.request_id)
                    .bind(&request.tracker)
                    .bind(&request.return_to)
                    .bind(request.fresh)
                    .bind(&request.reauth_device)
                    .bind(&request.reauth_user)
                    .bind(&request.client_net)
                    .bind(&request.client_prefix)
                    .bind(request.created_at)
                    .bind(request.expires_at),
                )
                .await?;
            if changed == 0 {
                // 128 random bits taken twice: never by chance.
                return Err(StoreError::Conflict.into());
            }
            Ok(End::Commit(evicted))
        })
    }

    async fn saml_request(&self, key: &str) -> StoreResult<Option<SamlRequest>> {
        self.fetch_opt(
            sql("SELECT * FROM saml_requests WHERE key = $1").bind(key),
            request_from,
        )
        .await
    }

    async fn count_saml_refusal(&self, key: &str, max: u32) -> StoreResult<bool> {
        with_retry!(self, "count_saml_refusal", |tx| {
            // The update locks the row: the next count waits for it, and
            // then reads what it wrote.
            tx.execute(sql(COUNT_REFUSAL).bind(key)).await?;
            let deleted = tx
                .execute(
                    sql("DELETE FROM saml_requests WHERE key = $1 AND refusals >= $2")
                        .bind(key)
                        .bind(i64::from(max)),
                )
                .await?;
            Ok(End::Commit(deleted > 0))
        })
    }

    async fn claim_saml_request(
        &self,
        key: &str,
        provider_id: &str,
        now: Millis,
    ) -> StoreResult<bool> {
        with_retry!(self, "claim_saml_request", |tx| {
            let deleted = tx
                .execute(
                    sql("DELETE FROM saml_requests
                         WHERE key = $1 AND provider_id = $2 AND expires_at > $3")
                    .bind(key)
                    .bind(provider_id)
                    .bind(now),
                )
                .await?;
            Ok(End::Commit(deleted > 0))
        })
    }

    async fn finish_saml_sign_in(
        &self,
        provider_id: &str,
        assertion_id: &str,
        replay_until: Millis,
        session: Option<&Session>,
        now: Millis,
    ) -> StoreResult<SamlFinish> {
        with_retry!(self, "finish_saml_sign_in", |tx| {
            let recorded = tx
                .execute(
                    sql(RECORD_ASSERTION)
                        .bind(provider_id)
                        .bind(assertion_id)
                        .bind(replay_until)
                        .bind(now),
                )
                .await?;
            if recorded == 0 {
                return Ok(End::Rollback(SamlFinish::Replayed));
            }
            if let Some(session) = session
                && tx.execute(sessions::insert_session(session)).await? == 0
            {
                return Err(StoreError::Conflict.into());
            }
            Ok(End::Commit(SamlFinish::Done))
        })
    }

    async fn delete_expired_saml_rows(&self, now: Millis) -> StoreResult<u64> {
        // Rows of no owner, deleted by their time: one transaction for
        // each table, and no decision.
        let requests = with_retry!(self, "delete_expired_saml_rows", |tx| {
            let n = tx
                .execute(sql("DELETE FROM saml_requests WHERE expires_at <= $1").bind(now))
                .await?;
            Ok(End::Commit(n))
        })?;
        let assertions = with_retry!(self, "delete_expired_saml_rows", |tx| {
            let n = tx
                .execute(sql("DELETE FROM saml_assertions WHERE expires_at <= $1").bind(now))
                .await?;
            Ok(End::Commit(n))
        })?;
        Ok(requests + assertions)
    }
}
