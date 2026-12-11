//! The migrations of a Postgres schema (P10, C22, C45): one baseline at the
//! SQLite migration of the same number, then twins numbered alike. Each is
//! applied in one transaction under an advisory lock on a key computed
//! from the schema's name, so that of two Hubs started at once one
//! migrates and the other waits and then finds nothing to do.

use super::installation::INSTALLATION_ID;
use super::tx::{ADVISORY_LOCK, advisory_key};
use super::{map_error, script, sql};
use crate::model::Millis;
use crate::repo::{StoreError, StoreResult};
use sqlx::postgres::PgConnection;
use sqlx::{Connection, Executor};

/// The migrations, in order: the baseline holds every SQLite migration up
/// to its number.
pub(crate) const MIGRATIONS: &[(i64, &str)] = &[
    (
        17,
        include_str!("../../migrations/postgres/0017_baseline.sql"),
    ),
    (
        18,
        include_str!("../../migrations/postgres/0018_podman.sql"),
    ),
    (
        19,
        include_str!("../../migrations/postgres/0019_remains.sql"),
    ),
    (
        20,
        include_str!("../../migrations/postgres/0020_installation.sql"),
    ),
    (
        21,
        include_str!("../../migrations/postgres/0021_members.sql"),
    ),
    (
        22,
        include_str!("../../migrations/postgres/0022_run_holder.sql"),
    ),
    (
        23,
        include_str!("../../migrations/postgres/0023_placement.sql"),
    ),
    (
        24,
        include_str!("../../migrations/postgres/0024_claims.sql"),
    ),
    (
        25,
        include_str!("../../migrations/postgres/0025_bound_count.sql"),
    ),
    (
        26,
        include_str!("../../migrations/postgres/0026_dashboard_token.sql"),
    ),
    (
        27,
        include_str!("../../migrations/postgres/0027_reviews.sql"),
    ),
    (
        28,
        include_str!("../../migrations/postgres/0028_review_proofs.sql"),
    ),
    (
        29,
        include_str!("../../migrations/postgres/0029_change_note.sql"),
    ),
    (31, include_str!("../../migrations/postgres/0031_hooks.sql")),
    (
        32,
        include_str!("../../migrations/postgres/0032_deployment_told.sql"),
    ),
];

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

/// How long a store that opens waits for another to finish a migration:
/// the migration lock's own wait, longer than the role's `lock_timeout`.
pub(crate) const LOCK_WAIT: &str = "SET LOCAL lock_timeout = '10min'";
/// The wait of `LOCK_WAIT`, for messages.
const LOCK_WAIT_MINUTES: u32 = 10;
/// A migration's script may take longer than one request's statement.
pub(crate) const SCRIPT_TIME: &str = "SET LOCAL statement_timeout = '1h'";
/// The client's limit on all of the migration (C42): the lock's wait, and
/// the script's time, and a margin.
pub(crate) const MIGRATION_LIMIT: std::time::Duration = std::time::Duration::from_secs(75 * 60);

/// Who holds the migration lock, when the role may see it.
const LOCK_HOLDER: &str = "SELECT pid FROM pg_locks
    WHERE locktype = 'advisory' AND granted AND database = (
        SELECT oid FROM pg_database WHERE datname = current_database())
      AND classid::bigint = (($1::bigint >> 32) & 4294967295)
      AND objid::bigint = ($1::bigint & 4294967295) AND objsubid = 1
    LIMIT 1";

/// The migration that makes the installation's id (C45).
pub(crate) const INSTALLATION_MIGRATION: i64 = 20;

/// Gives the installation the id its data directory holds, in the
/// transaction of [`INSTALLATION_MIGRATION`] (C56).
const ADOPT_INSTALLATION: &str = "UPDATE installation SET id = $1";

/// Applies the pending migrations, each in its own transaction under the
/// migration lock. `fence` is asked before each commit (C56). `adopt` is
/// the id the data directory holds: when the migration that makes the
/// installation's id runs on a schema that had migrations before, the
/// schema takes it instead of a new one (C56). With `only_new`, what a Hub
/// does before it holds the lease, nothing is applied to a schema that has
/// migrations by the time the migration lock is taken (C58(4)).
pub(crate) async fn migrate(
    conn: &mut PgConnection,
    schema: &str,
    now: Millis,
    fence: Option<&super::leases::Fence>,
    adopt: Option<&str>,
    only_new: bool,
) -> StoreResult<()> {
    let key = advisory_key(schema, "migrations", "");
    let mut first = true;
    loop {
        let mut tx = conn
            .begin_with(super::tx::BEGIN_WRITING)
            .await
            .map_err(map_error)?;
        sql(LOCK_WAIT).execute(&mut *tx).await.map_err(map_error)?;
        sql(SCRIPT_TIME)
            .execute(&mut *tx)
            .await
            .map_err(map_error)?;
        if let Err(e) = sql(ADVISORY_LOCK).bind(key).execute(&mut *tx).await {
            let refused = map_error(e);
            if !matches!(&refused, StoreError::Unavailable(why) if why.contains("55P03")) {
                return Err(refused);
            }
            tx.rollback().await.map_err(map_error)?;
            let holder: Option<i32> = sqlx::query_scalar(LOCK_HOLDER)
                .bind(key)
                .fetch_optional(&mut *conn)
                .await
                .map_err(map_error)?;
            let by = match holder {
                Some(pid) => format!("the server process {pid}"),
                None => "a session this role cannot see".to_owned(),
            };
            return Err(StoreError::Unavailable(format!(
                "the migration lock was held for {LOCK_WAIT_MINUTES} minutes by {by}: another \
                 Hub is migrating the schema, or a migration hangs"
            )));
        }
        sql(CREATE_RECORD)
            .execute(&mut *tx)
            .await
            .map_err(map_error)?;
        let recorded: Vec<i64> = sqlx::query_scalar(RECORDED)
            .fetch_all(&mut *tx)
            .await
            .map_err(map_error)?;
        // A schema found empty is looked at again under the migration
        // lock (C58(4)): one that has migrations by now, made by a Hub
        // started at the same time, is migrated further only by the Hub
        // that holds the `hub` lease, never before the lease.
        if only_new && first && !recorded.is_empty() {
            tx.rollback().await.map_err(map_error)?;
            return Ok(());
        }
        first = false;
        let Some((number, text)) = next(&recorded)? else {
            tx.rollback().await.map_err(map_error)?;
            return Ok(());
        };
        // Through `Executor` on the connection's own type: `RawSql::execute`,
        // generic over its executor, makes the future not `Send`.
        (&mut *tx).execute(script(text)).await.map_err(map_error)?;
        if number == INSTALLATION_MIGRATION
            && !recorded.is_empty()
            && let Some(id) = adopt
        {
            sql(ADOPT_INSTALLATION)
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(map_error)?;
        }
        sql(RECORD)
            .bind(number)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(map_error)?;
        if let Some(fence) = fence {
            fence.check()?;
            // The server's own check, as every writing transaction ends
            // (C57(1)); none while no lease is held: a new schema is
            // migrated before the lease, which lives in it, can exist.
            if super::leases::read_lease_for_commit(fence, &mut tx)
                .await
                .map_err(map_error)?
                == Some(false)
            {
                tx.rollback().await.map_err(map_error)?;
                return Err(super::leases::not_held_on_the_server());
            }
        }
        tx.commit().await.map_err(map_error)?;
    }
}

/// Whether the schema has no table yet: a new installation, which is
/// migrated before the `hub` lease can exist (C44).
pub(crate) async fn is_empty(conn: &mut PgConnection, schema: &str) -> StoreResult<bool> {
    let tables: i64 = sqlx::query_scalar(TABLES_IN_SCHEMA)
        .bind(schema)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_error)?;
    Ok(tables == 0)
}

const TABLES_IN_SCHEMA: &str = "SELECT count(*) FROM pg_tables WHERE schemaname = $1";

/// Whether the schema has the record of migrations.
const HAS_RECORD: &str = "SELECT to_regclass('schema_migrations') IS NOT NULL";

const NEWEST: &str = "SELECT max(number) FROM schema_migrations";

/// The newest migration the schema has; `None` for a schema without the
/// record or with nothing in it.
pub(crate) async fn applied(conn: &mut PgConnection) -> StoreResult<Option<i64>> {
    let has: bool = sqlx::query_scalar(HAS_RECORD)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_error)?;
    if !has {
        return Ok(None);
    }
    sqlx::query_scalar(NEWEST)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_error)
}

/// Refuses a schema that a newer release migrated.
pub(crate) async fn refuse_newer(conn: &mut PgConnection) -> StoreResult<()> {
    if let Some(applied) = applied(conn).await?
        && applied > SCHEMA_VERSION
    {
        return Err(StoreError::Unavailable(format!(
            "the database is at schema {applied}, and this release knows schema \
             {SCHEMA_VERSION}: it was written by a newer release"
        )));
    }
    Ok(())
}

/// Whether the table of the installation's id exists.
const HAS_INSTALLATION: &str = "SELECT to_regclass('installation') IS NOT NULL";

/// The installation's id, once migration 20 has made it.
pub(crate) async fn installation_id(conn: &mut PgConnection) -> StoreResult<Option<String>> {
    let has: bool = sqlx::query_scalar(HAS_INSTALLATION)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_error)?;
    if !has {
        return Ok(None);
    }
    sqlx::query_scalar(INSTALLATION_ID)
        .fetch_optional(&mut *conn)
        .await
        .map_err(map_error)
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
        // Each migration after the baseline is the one after the last that
        // was applied, with no gap (22 and 23 are both here) but the
        // numbers another branch has reserved and not merged yet, and none
        // follows the last.
        const RESERVED: &[i64] = &[30];
        let mut applied = vec![BASELINE];
        while let Some((n, _)) = next(&applied).unwrap() {
            let mut after = applied.last().unwrap() + 1;
            while RESERVED.contains(&after) {
                after += 1;
            }
            assert_eq!(n, after);
            assert_eq!(n, MIGRATIONS[applied.len()].0);
            applied.push(n);
        }
        assert_eq!(applied.len(), MIGRATIONS.len());
        assert_eq!(applied.last(), Some(&SCHEMA_VERSION));
        // A schema at the baseline takes each later migration, in order.
        let all: Vec<i64> = MIGRATIONS.iter().map(|(n, _)| *n).collect();
        for (at, n) in all.iter().enumerate().skip(1) {
            assert_eq!(next(&all[..at]).unwrap().map(|(n, _)| n), Some(*n));
        }
        assert_eq!(next(&all).unwrap().map(|(n, _)| n), None);
    }

    #[test]
    fn a_newer_schema_is_refused() {
        let refused = next(&[SCHEMA_VERSION + 1]).unwrap_err();
        assert!(matches!(refused, StoreError::Unavailable(why) if why.contains("newer release")));
    }
}
