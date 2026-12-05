//! What sign-in with host accounts needs: several counts of failed
//! sign-ins taken in one step, and the identities that share a uid or a
//! name with a host account.

use super::accounts::{
    COUNT_LOGIN_ATTEMPT, LOCK_LOGIN_ATTEMPT, LOGIN_ATTEMPT, PLACE_LOGIN_ATTEMPT, identity_from,
    login_attempt_from,
};
use super::tx::End;
use super::{PgStore, sql};
use crate::model::{AttemptPolicy, Identity, LoginAttempt, LoginReservations, Millis};
use crate::repo::{HostAccountRepo, StoreResult};
use openseat_types::id::EventId;
use std::collections::BTreeSet;
use std::net::IpAddr;

impl HostAccountRepo for PgStore {
    async fn reserve_login_attempts(
        &self,
        keys: &[(String, IpAddr, AttemptPolicy)],
        now: Millis,
    ) -> StoreResult<LoginReservations> {
        let asked: Vec<(&str, String, AttemptPolicy)> = keys
            .iter()
            .map(|(name, addr, policy)| (name.as_str(), addr.to_string(), *policy))
            .collect();
        // Every row, in ascending order of its key, so that two attempts
        // over the same rows cannot wait for each other.
        let rows: BTreeSet<(&str, &str)> = asked
            .iter()
            .map(|(name, addr, _)| (*name, addr.as_str()))
            .collect();
        with_retry!(self, "reserve_login_attempts", |tx| {
            for (name, addr) in &rows {
                tx.execute(
                    sql(PLACE_LOGIN_ATTEMPT)
                        .bind(EventId::new().to_string())
                        .bind(now)
                        .bind(*name)
                        .bind(*addr),
                )
                .await?;
            }
            for (name, addr) in &rows {
                tx.guard_row(sql(LOCK_LOGIN_ATTEMPT).bind(*name).bind(*addr))
                    .await?;
            }
            let mut current: Vec<LoginAttempt> = Vec::with_capacity(asked.len());
            let mut refused: Option<LoginAttempt> = None;
            for (name, addr, policy) in &asked {
                let Some(row) = tx
                    .optional(
                        sql(LOGIN_ATTEMPT).bind(*name).bind(addr),
                        login_attempt_from,
                    )
                    .await?
                else {
                    // The counter went between its placing and its lock:
                    // run again.
                    return Err(super::tx::TxError::Retry(super::tx::COUNTER_GONE));
                };
                // A row of revision 0 was placed here: nothing is counted
                // in it.
                if row.revision > 0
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
                // Nothing is counted, and the rows placed here go.
                return Ok(End::Rollback(LoginReservations::Refused(row)));
            }
            let mut stored = Vec::with_capacity(asked.len());
            for ((name, addr, policy), row) in asked.iter().zip(&current) {
                let failures = row.failures.saturating_add(1);
                stored.push(
                    tx.one(
                        sql(COUNT_LOGIN_ATTEMPT)
                            .bind(*name)
                            .bind(addr)
                            .bind(now)
                            .bind(failures)
                            .bind(now.saturating_add(policy.delay_after(failures))),
                        login_attempt_from,
                    )
                    .await?,
                );
            }
            Ok(End::Commit(LoginReservations::Allowed(stored)))
        })
    }

    async fn identities_conflicting(
        &self,
        provider: &str,
        prefix: &str,
        suffix: &str,
    ) -> StoreResult<Vec<Identity>> {
        // Compared by length and text, not with `LIKE`, whose `_` and `%`
        // are letters of a host name.
        self.fetch_list(
            sql("SELECT * FROM identities WHERE provider = $1
                   AND ((length($2) > 0 AND substr(subject, 1, length($2)) = $2)
                     OR (length($3) > 0 AND length(subject) >= length($3)
                         AND substr(subject, length(subject) - length($3) + 1) = $3))
                 ORDER BY created_at, id")
            .bind(provider)
            .bind(prefix)
            .bind(suffix),
            identity_from,
        )
        .await
    }
}
