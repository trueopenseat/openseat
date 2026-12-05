//! The migrations of a Postgres schema (P10, C22, C45): one baseline at the
//! SQLite migration of the same number, then twins numbered alike. Each is
//! applied in one transaction under an advisory lock on a key computed
//! from the schema's name, so that of two Hubs started at once one
//! migrates and the other waits and then finds nothing to do.

use super::tx::{ADVISORY_LOCK, advisory_key};
use super::{map_error, script, sql};
use crate::model::Millis;
use crate::repo::{StoreError, StoreResult};
use sqlx::Connection;
use sqlx::postgres::PgConnection;

/// The migrations, in order: the baseline holds every SQLite migration up
/// to its number.
pub(crate) const MIGRATIONS: &[(i64, &str)] = &[(
    17,
    include_str!("../../migrations/postgres/0017_baseline.sql"),
)];

/// The number of the newest migration.
pub(crate) const SCHEMA_VERSION: i64 = MIGRATIONS[MIGRATIONS.len() - 1].0;

/// The number of the baseline: no migration below it exists here.
const BASELINE: i64 = MIGRATIONS[0].0;

/// Made inside the locked transaction, so that two Hubs cannot race to
/// make it (L-3).
const CREATE_RECORD: &str = "CREATE TABLE IF NOT EXISTS schema_migrations (
    number bigint PRIMARY KEY NOT NULL,
    applied_at bigint NOT NULL
)";

const RECORDED: &str = "SELECT number FROM schema_migrations ORDER BY number";

const RECORD: &str = "INSERT INTO schema_migrations (number, applied_at) VALUES ($1, $2)";

/// Applies the pending migrations, each in its own transaction under the
/// migration lock.
pub(crate) async fn migrate(conn: &mut PgConnection, schema: &str, now: Millis) -> StoreResult<()> {
    let key = advisory_key(schema, "migrations", "");
    loop {
        let mut tx = conn.begin().await.map_err(map_error)?;
        sql(ADVISORY_LOCK)
            .bind(key)
            .execute(&mut *tx)
            .await
            .map_err(map_error)?;
        sql(CREATE_RECORD)
            .execute(&mut *tx)
            .await
            .map_err(map_error)?;
        let recorded: Vec<i64> = sqlx::query_scalar(RECORDED)
            .fetch_all(&mut *tx)
            .await
            .map_err(map_error)?;
        let Some((number, text)) = next(&recorded)? else {
            tx.rollback().await.map_err(map_error)?;
            return Ok(());
        };
        script(text).execute(&mut *tx).await.map_err(map_error)?;
        sql(RECORD)
            .bind(number)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(map_error)?;
        tx.commit().await.map_err(map_error)?;
    }
}

/// The next migration to apply to a schema that has `recorded`; `None`
/// when it has every one. Refuses a schema newer than this release, and
/// one that lacks a migration below its newest.
fn next(recorded: &[i64]) -> StoreResult<Option<(i64, &'static str)>> {
    let applied = recorded.iter().copied().max().unwrap_or(0);
    if applied > SCHEMA_VERSION {
        return Err(StoreError::Unavailable(format!(
            "the database is at schema {applied}, and this release knows schema \
             {SCHEMA_VERSION}: it was written by a newer release"
        )));
    }
    if let Some(missing) = MIGRATIONS
        .iter()
        .map(|(n, _)| *n)
        .find(|n| *n < applied && !recorded.contains(n))
    {
        return Err(StoreError::Unavailable(format!(
            "the database has migration {applied} but not migration {missing}, which comes \
             before it: it was made by a development build that lacked migration {missing}"
        )));
    }
    if applied > 0 && applied < BASELINE {
        return Err(StoreError::Unavailable(format!(
            "the database is at schema {applied}, older than this release's first, {BASELINE}"
        )));
    }
    Ok(MIGRATIONS
        .iter()
        .find(|(n, _)| *n > applied)
        .map(|(n, text)| (*n, *text)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrations_are_in_order_from_the_baseline() {
        assert!(MIGRATIONS.windows(2).all(|pair| pair[0].0 < pair[1].0));
        assert_eq!(next(&[]).unwrap().map(|(n, _)| n), Some(BASELINE));
        assert_eq!(next(&[SCHEMA_VERSION]).unwrap().map(|(n, _)| n), None);
    }

    #[test]
    fn a_newer_schema_is_refused() {
        let refused = next(&[SCHEMA_VERSION + 1]).unwrap_err();
        assert!(matches!(refused, StoreError::Unavailable(why) if why.contains("newer release")));
    }
}
