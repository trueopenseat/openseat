//! `saml_requests` and `saml_assertions`: sign-ins through SAML providers.

use super::{SqliteStore, StoreError, execute, fetch_opt, get, map_error, sessions};
use crate::model::{Millis, SamlFinish, SamlRequest, Session};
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
        created_at: get(row, "created_at")?,
        expires_at: get(row, "expires_at")?,
    })
}

impl SamlRepo for SqliteStore {
    async fn insert_saml_request(
        &self,
        request: &SamlRequest,
        per_net_max: u32,
        total_max: u32,
    ) -> StoreResult<bool> {
        // One writer: the counts and the insert are not interleaved with
        // another start's.
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let (of_net, all): (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(client_net = ?1), 0), COUNT(*)
             FROM saml_requests WHERE expires_at > ?2",
        )
        .bind(&request.client_net)
        .bind(request.created_at)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_error)?;
        if of_net >= i64::from(per_net_max) || all >= i64::from(total_max) {
            return Ok(false);
        }
        let changed = execute(
            sqlx::query(
                "INSERT INTO saml_requests (key, provider_id, nonce_hash, request_id, tracker,
                    return_to, fresh, reauth_device, reauth_user, client_net, created_at,
                    expires_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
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
        Ok(true)
    }

    async fn saml_request(&self, key: &str) -> StoreResult<Option<SamlRequest>> {
        fetch_opt(
            sqlx::query("SELECT * FROM saml_requests WHERE key = ?").bind(key),
            &self.readers,
            request_from,
        )
        .await
    }

    async fn finish_saml_sign_in(
        &self,
        key: &str,
        provider_id: &str,
        assertion_id: &str,
        replay_until: Millis,
        session: Option<&Session>,
        now: Millis,
    ) -> StoreResult<SamlFinish> {
        // Dropping the transaction without a commit rolls it back.
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let deleted = execute(
            sqlx::query(
                "DELETE FROM saml_requests
                 WHERE key = ?1 AND provider_id = ?2 AND expires_at > ?3",
            )
            .bind(key)
            .bind(provider_id)
            .bind(now),
            &mut *tx,
        )
        .await?;
        if deleted == 0 {
            return Ok(SamlFinish::RequestGone);
        }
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
            let sql = format!("DELETE FROM {table} WHERE expires_at <= ?");
            deleted += execute(sqlx::query(&sql).bind(now), &mut *tx).await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(deleted)
    }
}
