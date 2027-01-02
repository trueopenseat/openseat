//! `saml_requests` and `saml_assertions`: sign-ins through SAML providers.

use super::{SqliteStore, StoreError, built, execute, fetch_opt, get, map_error, sessions};
use crate::model::{Millis, SamlCaps, SamlFinish, SamlRequest, Session};
use crate::repo::{SamlRepo, StoreResult};
use sqlx::sqlite::SqliteRow;

fn request_from(row: &SqliteRow) -> StoreResult<SamlRequest> {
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

/// The unexpired waiting sign-ins of one `client_net`: `?1` the address,
/// `?2` now.
const WAITING_OF_NET: &str = "SELECT COUNT(*) FROM saml_requests
     WHERE client_net = ?1 AND expires_at > ?2";

/// The unexpired waiting sign-ins of one `client_prefix`: `?1` the
/// network, `?2` now.
const WAITING_OF_PREFIX: &str = "SELECT COUNT(*) FROM saml_requests
     WHERE client_prefix = ?1 AND expires_at > ?2";

/// The unexpired waiting sign-ins of everyone: `?1` now.
const WAITING: &str = "SELECT COUNT(*) FROM saml_requests INDEXED BY saml_requests_client_prefix
     WHERE expires_at > ?1";

/// Deletes the oldest unexpired waiting sign-in of one `client_net`: `?1`
/// the address, `?2` now.
const EVICT_OF_NET: &str = "DELETE FROM saml_requests WHERE key = (
        SELECT key FROM saml_requests INDEXED BY saml_requests_client_net
        WHERE client_net = ?1 AND expires_at > ?2
        ORDER BY created_at, key
        LIMIT 1)";

/// Deletes the oldest unexpired waiting sign-in of one `client_prefix`:
/// `?1` the network, `?2` now.
const EVICT_OF_PREFIX: &str = "DELETE FROM saml_requests WHERE key = (
        SELECT key FROM saml_requests INDEXED BY saml_requests_client_prefix
        WHERE client_prefix = ?1 AND expires_at > ?2
        ORDER BY created_at, key
        LIMIT 1)";

/// Deletes the oldest unexpired waiting sign-in of the `client_prefix`
/// with the most, and of those the one with the oldest: `?1` now. A flood
/// from a few networks makes room from its own rows, not from others'.
const EVICT_OF_MOST: &str = "DELETE FROM saml_requests WHERE key = (
        SELECT key FROM saml_requests INDEXED BY saml_requests_client_prefix
        WHERE expires_at > ?1 AND client_prefix = (
            SELECT client_prefix FROM saml_requests INDEXED BY saml_requests_client_prefix
            WHERE expires_at > ?1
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

impl SamlRepo for SqliteStore {
    async fn insert_saml_request(&self, request: &SamlRequest, caps: SamlCaps) -> StoreResult<u64> {
        // One writer: the counts, the deletions and the insert are not
        // interleaved with another start's.
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let now = request.created_at;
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
            let waiting: i64 = sqlx::query_scalar(count)
                .bind(scope)
                .bind(now)
                .fetch_one(&mut *tx)
                .await
                .map_err(map_error)?;
            for _ in 0..over(waiting, max) {
                let changed = execute(sqlx::query(evict).bind(scope).bind(now), &mut *tx).await?;
                if changed == 0 {
                    break;
                }
                evicted += changed;
            }
        }
        let waiting: i64 = sqlx::query_scalar(WAITING)
            .bind(now)
            .fetch_one(&mut *tx)
            .await
            .map_err(map_error)?;
        for _ in 0..over(waiting, caps.total) {
            let changed = execute(sqlx::query(EVICT_OF_MOST).bind(now), &mut *tx).await?;
            if changed == 0 {
                break;
            }
            evicted += changed;
        }
        let changed = execute(
            sqlx::query(
                "INSERT INTO saml_requests (key, provider_id, nonce_hash, request_id, tracker,
                    return_to, fresh, reauth_device, reauth_user, client_net, client_prefix,
                    created_at, expires_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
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
            &mut *tx,
        )
        .await?;
        if changed == 0 {
            // 128 random bits taken twice: never by chance.
            return Err(StoreError::Conflict);
        }
        tx.commit().await.map_err(map_error)?;
        Ok(evicted)
    }

    async fn saml_request(&self, key: &str) -> StoreResult<Option<SamlRequest>> {
        fetch_opt(
            sqlx::query("SELECT * FROM saml_requests WHERE key = ?").bind(key),
            &self.readers,
            request_from,
        )
        .await
    }

    async fn count_saml_refusal(&self, key: &str, max: u32) -> StoreResult<bool> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        execute(
            sqlx::query("UPDATE saml_requests SET refusals = refusals + 1 WHERE key = ?").bind(key),
            &mut *tx,
        )
        .await?;
        let deleted = execute(
            sqlx::query("DELETE FROM saml_requests WHERE key = ? AND refusals >= ?")
                .bind(key)
                .bind(i64::from(max)),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(deleted > 0)
    }

    async fn claim_saml_request(
        &self,
        key: &str,
        provider_id: &str,
        now: Millis,
    ) -> StoreResult<bool> {
        let deleted = execute(
            sqlx::query(
                "DELETE FROM saml_requests
                 WHERE key = ?1 AND provider_id = ?2 AND expires_at > ?3",
            )
            .bind(key)
            .bind(provider_id)
            .bind(now),
            &self.writer,
        )
        .await?;
        Ok(deleted > 0)
    }

    async fn finish_saml_sign_in(
        &self,
        provider_id: &str,
        assertion_id: &str,
        replay_until: Millis,
        session: Option<&Session>,
        now: Millis,
    ) -> StoreResult<SamlFinish> {
        // Dropping the transaction without a commit rolls it back.
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        // A record whose time is over no longer counts: an assertion that
        // old is refused before it gets here.
        let recorded = execute(
            sqlx::query(
                "INSERT INTO saml_assertions (provider_id, assertion_id, expires_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT (provider_id, assertion_id) DO UPDATE SET expires_at = ?3
                 WHERE saml_assertions.expires_at <= ?4",
            )
            .bind(provider_id)
            .bind(assertion_id)
            .bind(replay_until)
            .bind(now),
            &mut *tx,
        )
        .await?;
        if recorded == 0 {
            return Ok(SamlFinish::Replayed);
        }
        if let Some(session) = session
            && execute(sessions::insert_session(session), &mut *tx).await? == 0
        {
            return Err(StoreError::Conflict);
        }
        tx.commit().await.map_err(map_error)?;
        Ok(SamlFinish::Done)
    }

    async fn delete_expired_saml_rows(&self, now: Millis) -> StoreResult<u64> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let mut deleted = 0;
        for table in ["saml_requests", "saml_assertions"] {
            let sql = built(
                "DELETE FROM {table} WHERE expires_at <= ?",
                &[("{table}", table)],
            );
            deleted += execute(sqlx::query(sql).bind(now), &mut *tx).await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(deleted)
    }
}
