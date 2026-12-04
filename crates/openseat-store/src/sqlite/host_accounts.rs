//! What sign-in with host accounts needs: several counts of failed
//! sign-ins taken in one step, and the identities that share a uid or a
//! name with a host account.

use super::accounts::{identity_from, login_attempt_from};
use super::{SqliteStore, fetch_list, fetch_opt, map_error};
use crate::model::{AttemptPolicy, Identity, LoginAttempt, LoginReservations, Millis};
use crate::repo::{HostAccountRepo, StoreError, StoreResult};
use openseat_types::id::EventId;
use std::net::IpAddr;

impl HostAccountRepo for SqliteStore {
    async fn reserve_login_attempts(
        &self,
        keys: &[(String, IpAddr, AttemptPolicy)],
        now: Millis,
    ) -> StoreResult<LoginReservations> {
        // The writer has one connection, so the reads and the writes of
        // this transaction are one step for every other attempt.
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let mut current: Vec<Option<LoginAttempt>> = Vec::with_capacity(keys.len());
        let mut refused: Option<LoginAttempt> = None;
        for (name, addr, policy) in keys {
            let row = fetch_opt(
                sqlx::query("SELECT * FROM login_attempts WHERE user_name = ? AND client_addr = ?")
                    .bind(name)
                    .bind(addr.to_string()),
                &mut *tx,
                login_attempt_from,
            )
            .await?;
            if let Some(row) = &row
                && row.failures >= policy.free_failures
                && now < row.next_allowed_at
                && refused
                    .as_ref()
                    .is_none_or(|r| r.next_allowed_at < row.next_allowed_at)
            {
                refused = Some(row.clone());
            }
            current.push(row);
        }
        if let Some(row) = refused {
            // Nothing was written; the transaction ends unchanged.
            return Ok(LoginReservations::Refused(row));
        }
        let mut stored = Vec::with_capacity(keys.len());
        for ((name, addr, policy), row) in keys.iter().zip(&current) {
            let failures = row.as_ref().map_or(0, |r| r.failures).saturating_add(1);
            let written = fetch_opt(
                sqlx::query(
                    "INSERT INTO login_attempts (id, created_at, updated_at, revision, user_name,
                        client_addr, failures, next_allowed_at)
                     VALUES (?1, ?2, ?2, 1, ?3, ?4, ?5, ?6)
                     ON CONFLICT (user_name, client_addr) DO UPDATE SET
                        updated_at = excluded.updated_at,
                        revision = login_attempts.revision + 1,
                        failures = excluded.failures,
                        next_allowed_at = excluded.next_allowed_at
                     RETURNING *",
                )
                .bind(EventId::new().to_string())
                .bind(now)
                .bind(name)
                .bind(addr.to_string())
                .bind(failures)
                .bind(now.saturating_add(policy.delay_after(failures))),
                &mut *tx,
                login_attempt_from,
            )
            .await?;
            stored.push(written.ok_or_else(|| {
                StoreError::Unavailable("a sign-in count was not stored".to_owned())
            })?);
        }
        tx.commit().await.map_err(map_error)?;
        Ok(LoginReservations::Allowed(stored))
    }

    async fn identities_conflicting(
        &self,
        provider: &str,
        prefix: &str,
        suffix: &str,
    ) -> StoreResult<Vec<Identity>> {
        // Compared by length and text, not with `LIKE`, whose `_` and `%`
        // are letters of a host name.
        fetch_list(
            sqlx::query(
                "SELECT * FROM identities WHERE provider = ?1
                   AND ((length(?2) > 0 AND substr(subject, 1, length(?2)) = ?2)
                     OR (length(?3) > 0 AND length(subject) >= length(?3)
                         AND substr(subject, length(subject) - length(?3) + 1) = ?3))
                 ORDER BY created_at, id",
            )
            .bind(provider)
            .bind(prefix)
            .bind(suffix),
            &self.readers,
            identity_from,
        )
        .await
    }
}
