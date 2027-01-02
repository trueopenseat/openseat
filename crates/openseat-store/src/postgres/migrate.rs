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
    (
        30,
        include_str!("../../migrations/postgres/0030_confirm.sql"),
    ),
    (31, include_str!("../../migrations/postgres/0031_hooks.sql")),
    (
        32,
        include_str!("../../migrations/postgres/0032_deployment_told.sql"),
    ),
    (
        33,
        include_str!("../../migrations/postgres/0033_drained.sql"),
    ),
    (
        34,
        include_str!("../../migrations/postgres/0034_release.sql"),
    ),
    (
        35,
        include_str!("../../migrations/postgres/0035_remote_instances.sql"),
    ),
    (
        36,
        include_str!("../../migrations/postgres/0036_remote_sweeps.sql"),
    ),
    (
        37,
        include_str!("../../migrations/postgres/0037_remote_capacity.sql"),
    ),
    (
        38,
        include_str!("../../migrations/postgres/0038_hub_lock.sql"),
    ),
    (39, include_str!("../../migrations/postgres/0039_roles.sql")),
    (
        40,
        include_str!("../../migrations/postgres/0040_galaxies.sql"),
    ),
    (
        41,
        include_str!("../../migrations/postgres/0041_volume_former_users.sql"),
    ),
    (
        42,
        include_str!("../../migrations/postgres/0042_generated_values.sql"),
    ),
    (
        43,
        include_str!("../../migrations/postgres/0043_cargo_caches.sql"),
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

const RECORDED: &str =
    "SELECT number FROM schema_migrations WHERE number <> 1000000 ORDER BY number";

const RECORD: &str = "INSERT INTO schema_migrations (number, applied_at) VALUES ($1, $2)";

/// From the migration that adds the column on, the record says which
/// release added the migration (C13, C105).
const RECORD_RELEASE: &str =
    "INSERT INTO schema_migrations (number, applied_at, release_serial) VALUES ($1, $2, $3)";

/// The migrations a database has that this release does not know, with the
/// release that added each.
const UNKNOWN: &str = "SELECT number, release_serial FROM schema_migrations
     WHERE number > $1 AND number <> 1000000 ORDER BY number";

/// How long a store that opens waits for another to finish a migration:
/// the migration lock's own wait, longer than the role's `lock_timeout`.
pub(crate) const LOCK_WAIT: &str = "SET LOCAL lock_timeout = '10min'";
/// The wait of `LOCK_WAIT`, for messages.
const LOCK_WAIT_MINUTES: u32 = 10;
/// How long one migration's statements wait for a lock on a table that
/// serving members use (§7, C105): short, so that the migration never
/// queues behind a long transaction and so blocks the requests that queue
/// behind it. The migration is tried again after the wait.
pub(crate) const STATEMENT_LOCK_WAIT: &str = "SET LOCAL lock_timeout = '5s'";
/// How many times one migration is tried when it cannot get its lock.
const STATEMENT_TRIES: u32 = 6;
/// The pause between two tries.
const STATEMENT_PAUSE: std::time::Duration = std::time::Duration::from_secs(1);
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

/// The number the record of Hubs outside the cluster has in
/// `schema_migrations` (stage 6, 6.4-J). It is no migration: it is
/// written by a Hub outside only, with the serial no binary's own reaches
/// ([`crate::releases::MUST_KNOW_SERIAL`]), so that every Hub of release
/// 6.4-D, which knows no such record, finds a migration it does not know
/// from a release more than one ahead and refuses the database (C104 (4)).
/// A Hub that knows it leaves it out of every reading of the record. No
/// migration may ever be numbered 1000000.
pub const OUTSIDE_RECORD: i64 = 1_000_000;

/// Records that a Hub outside the cluster uses the database.
const RECORD_OUTSIDE: &str = "INSERT INTO schema_migrations (number, applied_at, release_serial)
    VALUES (1000000, $1, 4294967295) ON CONFLICT (number) DO NOTHING";

/// Whether the record of Hubs outside is made.
const OUTSIDE_RECORDED: &str =
    "SELECT EXISTS (SELECT 1 FROM schema_migrations WHERE number = 1000000)";

/// Makes the record of Hubs outside (see [`OUTSIDE_RECORD`]); once made, it
/// stays.
pub(crate) async fn record_outside(conn: &mut PgConnection, now: Millis) -> StoreResult<()> {
    let mut tx = conn
        .begin_with(super::tx::BEGIN_WRITING)
        .await
        .map_err(map_error)?;
    sqlx::query(RECORD_OUTSIDE)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(map_error)?;
    tx.commit().await.map_err(map_error)
}

/// Whether the record of Hubs outside is made.
pub(crate) async fn outside_recorded(conn: &mut PgConnection) -> StoreResult<bool> {
    sqlx::query_scalar(OUTSIDE_RECORDED)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_error)
}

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
    let mut tries = 0u32;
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
        let newest = recorded.iter().copied().max().unwrap_or(0);
        let unknown = if newest > SCHEMA_VERSION {
            unknown_migrations(&mut tx).await?
        } else {
            Vec::new()
        };
        let Some((number, text)) = next(&recorded, &unknown)? else {
            tx.rollback().await.map_err(map_error)?;
            return Ok(());
        };
        // Through `Executor` on the connection's own type: `RawSql::execute`,
        // generic over its executor, makes the future not `Send`.
        sql(STATEMENT_LOCK_WAIT)
            .execute(&mut *tx)
            .await
            .map_err(map_error)?;
        if let Err(e) = (&mut *tx).execute(script(text)).await {
            let refused = map_error(e);
            let lock_wait = matches!(&refused, StoreError::Unavailable(why)
                if why.contains("55P03") || why.contains("40P01"));
            if !lock_wait {
                return Err(refused);
            }
            // The migration waited for a table that a member's long
            // transaction holds, or it and a member waited for each other
            // and the server ended it (a deadlock): nothing is kept of it,
            // and it is tried again (§7).
            tx.rollback().await.map_err(map_error)?;
            tries += 1;
            if tries >= STATEMENT_TRIES {
                return Err(StoreError::Unavailable(format!(
                    "migration {number} could not get its lock in {tries} tries: a transaction \
                     of a running member holds a table it changes"
                )));
            }
            tokio::time::sleep(STATEMENT_PAUSE).await;
            continue;
        }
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
        if number >= crate::releases::RECORDED_FROM {
            sql(RECORD_RELEASE)
                .bind(number)
                .bind(now)
                .bind(i64::from(crate::releases::recorded_serial(number)))
                .execute(&mut *tx)
                .await
                .map_err(map_error)?;
        } else {
            sql(RECORD)
                .bind(number)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(map_error)?;
        }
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

/// Its one column is named `max`.
pub(crate) const NEWEST: &str = "SELECT max(number) FROM schema_migrations WHERE number <> 1000000";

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

/// The migrations the schema has beyond this release's, with the serial of
/// the release that added each. Only asked of a schema whose newest
/// migration is above this release's: it was made by a release that has
/// the column.
async fn unknown_migrations(conn: &mut PgConnection) -> StoreResult<Vec<(i64, u32)>> {
    let rows: Vec<(i64, i64)> = sqlx::query_as(UNKNOWN)
        .bind(SCHEMA_VERSION)
        .fetch_all(&mut *conn)
        .await
        .map_err(map_error)?;
    Ok(rows
        .into_iter()
        .map(|(n, s)| (n, u32::try_from(s).unwrap_or(u32::MAX)))
        .collect())
}

const HAS_RELEASE_COLUMN: &str = "SELECT EXISTS (SELECT 1 FROM information_schema.columns
    WHERE table_schema = current_schema() AND table_name = 'schema_migrations'
      AND column_name = 'release_serial')";

/// The migrations the schema records, each with the serial of the release
/// that added it (1 for those recorded before the column existed); empty
/// for a schema without the record.
pub(crate) async fn recorded_with_releases(
    conn: &mut PgConnection,
) -> StoreResult<Vec<(i64, u32)>> {
    let has: bool = sqlx::query_scalar(HAS_RECORD)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_error)?;
    if !has {
        return Ok(Vec::new());
    }
    let with_release: bool = sqlx::query_scalar(HAS_RELEASE_COLUMN)
        .fetch_one(&mut *conn)
        .await
        .map_err(map_error)?;
    let rows: Vec<(i64, i64)> = if with_release {
        sqlx::query_as(
            "SELECT number, release_serial FROM schema_migrations
             WHERE number <> 1000000 ORDER BY number",
        )
    } else {
        sqlx::query_as(
            "SELECT number, 1::bigint FROM schema_migrations
             WHERE number <> 1000000 ORDER BY number",
        )
    }
    .fetch_all(&mut *conn)
    .await
    .map_err(map_error)?;
    Ok(rows
        .into_iter()
        .map(|(n, s)| (n, u32::try_from(s).unwrap_or(u32::MAX)))
        .collect())
}

/// Refuses a schema that a release more than one ahead migrated (C13).
pub(crate) async fn refuse_newer(conn: &mut PgConnection) -> StoreResult<()> {
    if let Some(applied) = applied(conn).await?
        && applied > SCHEMA_VERSION
    {
        let unknown = unknown_migrations(conn).await?;
        refuse_too_new(applied, &unknown)?;
    }
    Ok(())
}

fn refuse_too_new(applied: i64, unknown: &[(i64, u32)]) -> StoreResult<()> {
    let own = openseat_types::release::serial();
    match crate::releases::too_new(unknown, own) {
        Some(found) => Err(StoreError::Unavailable(crate::releases::refusal(
            applied,
            SCHEMA_VERSION,
            found,
            own,
        ))),
        None => Ok(()),
    }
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
/// when it has every one. Refuses a schema that a release more than one
/// ahead migrated (`unknown`: the migrations beyond this release's, each
/// with its release's serial), and one that lacks a migration below its
/// newest.
fn next(recorded: &[i64], unknown: &[(i64, u32)]) -> StoreResult<Option<(i64, &'static str)>> {
    let applied = recorded.iter().copied().max().unwrap_or(0);
    if applied > SCHEMA_VERSION {
        refuse_too_new(applied, unknown)?;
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
        assert_eq!(next(&[], &[]).unwrap().map(|(n, _)| n), Some(BASELINE));
        // Each migration after the baseline is the one after the last that
        // was applied, with no gap, and none follows the last.
        let mut applied = vec![BASELINE];
        while let Some((n, _)) = next(&applied, &[]).unwrap() {
            let after = applied.last().unwrap() + 1;
            assert_eq!(n, after);
            assert_eq!(n, MIGRATIONS[applied.len()].0);
            applied.push(n);
        }
        assert_eq!(applied.len(), MIGRATIONS.len());
        assert_eq!(applied.last(), Some(&SCHEMA_VERSION));
        // A schema at the baseline takes each later migration, in order.
        let all: Vec<i64> = MIGRATIONS.iter().map(|(n, _)| *n).collect();
        for (at, n) in all.iter().enumerate().skip(1) {
            assert_eq!(next(&all[..at], &[]).unwrap().map(|(n, _)| n), Some(*n));
        }
        assert_eq!(next(&all, &[]).unwrap().map(|(n, _)| n), None);
    }

    #[test]
    fn a_schema_more_than_one_release_ahead_is_refused() {
        let own = openseat_types::release::serial();
        let mut ahead: Vec<i64> = MIGRATIONS.iter().map(|(n, _)| *n).collect();
        ahead.push(SCHEMA_VERSION + 1);
        // One release ahead: served, with nothing to apply.
        assert!(
            next(&ahead, &[(SCHEMA_VERSION + 1, own + 1)])
                .unwrap()
                .is_none()
        );
        // Two ahead: refused, whatever number it has.
        let refused = next(&ahead, &[(SCHEMA_VERSION + 1, own + 2)]).unwrap_err();
        assert!(matches!(refused, StoreError::Unavailable(why) if why.contains("one ahead")));
    }

    /// The text of the collaborator's permissions in migration 39.
    const COLLABORATOR_TEXT: &str = "space.deploy space.deployments.read space.logs.read \
        space.open space.outputs.read space.runs.read space.runs.start space.schedule.edit \
        space.secrets.edit space.settings.edit space.settings.read";

    #[tokio::test]
    async fn the_roles_migration_seeds_the_six_roles_and_changes_no_other_row() {
        use crate::conformance::{group, space, token, user};
        use crate::model::{AccessRule, Principal, SpaceRole};
        use crate::repo::{AccessRepo, GroupRepo, SpaceRepo, TokenRepo, UserRepo};
        use crate::testing_galaxies::UNDO_ON_POSTGRES;
        let name = "the_roles_migration_seeds_the_six_roles_and_changes_no_other_row";
        let Some(server) = crate::testing_postgres::server_or_skip(name) else {
            return;
        };
        let made = server.fresh().await;
        let store = crate::postgres::PgStore::open(&made.settings(), 1)
            .await
            .unwrap();
        let carol = user("carol");
        store.insert_user(&carol).await.unwrap();
        let sales = space("sales", &carol);
        store.insert_space(&sales).await.unwrap();
        let rule = AccessRule {
            created_at: 5,
            space_id: sales.id,
            principal: Principal::User(carol.id),
            role: SpaceRole::Viewer,
            galaxy_bound: false,
        };
        store.put_access_rule(&rule).await.unwrap();
        let tok = token(&carol, "hash-1");
        store.insert_token(&tok).await.unwrap();
        let team = group("team");
        store.insert_group(&team).await.unwrap();
        store.close().await;
        drop(store);

        // The schema as migration 38 left it: 39 and 40 are taken out.
        let mut conn = made.admin().await;
        sqlx::raw_sql(UNDO_ON_POSTGRES)
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::raw_sql(
            "DROP TABLE roles; DROP TABLE access_revision;
             ALTER TABLE groups DROP COLUMN server_role;
             DELETE FROM schema_migrations WHERE number = 39",
        )
        .execute(&mut conn)
        .await
        .unwrap();

        let store = crate::postgres::PgStore::open(&made.settings(), 2)
            .await
            .unwrap();
        assert_eq!(store.user_by_name("carol").await.unwrap(), Some(carol));
        assert_eq!(store.list_access_rules(sales.id).await.unwrap(), [rule]);
        assert_eq!(store.token_by_hash("hash-1").await.unwrap(), Some(tok));

        type Row = (
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            bool,
            bool,
            i64,
        );
        let roles: Vec<Row> = sqlx::query_as(
            "SELECT kind, key, name, permissions, reach, every_space, locked, seeded, revision
             FROM roles WHERE kind <> 'galaxy' ORDER BY kind, key",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        let own = |k: &str,
                   key: &str,
                   perms: &str,
                   reach: Option<&str>,
                   every: Option<&str>,
                   locked|
         -> Row {
            (
                k.to_owned(),
                key.to_owned(),
                key.to_owned(),
                perms.to_owned(),
                reach.map(str::to_owned),
                every.map(str::to_owned),
                locked,
                true,
                1,
            )
        };
        assert_eq!(
            roles,
            [
                own("server", "admin", "*", Some("*"), Some("owner"), true),
                own(
                    "server",
                    "publisher",
                    "server.spaces.create",
                    Some("*"),
                    None,
                    false
                ),
                own("server", "viewer", "", Some("viewer"), None, false),
                own(
                    "space",
                    "collaborator",
                    COLLABORATOR_TEXT,
                    None,
                    None,
                    false
                ),
                own("space", "owner", "*", None, None, true),
                own(
                    "space",
                    "viewer",
                    "space.open space.runs.read",
                    None,
                    None,
                    false
                ),
            ]
        );
        let revision: Vec<(i64, i64)> = sqlx::query_as("SELECT id, value FROM access_revision")
            .fetch_all(&mut conn)
            .await
            .unwrap();
        // One from this migration, and one from the galaxy roles of 40.
        assert_eq!(revision, [(1, 2)]);
        let held: Vec<Option<String>> = sqlx::query_scalar("SELECT server_role FROM groups")
            .fetch_all(&mut conn)
            .await
            .unwrap();
        assert_eq!(held, [None::<String>]);
        for r in openseat_types::permissions::SEEDED {
            let kind = match r.kind {
                openseat_types::permissions::RoleKind::Server => "server",
                openseat_types::permissions::RoleKind::Space => "space",
                openseat_types::permissions::RoleKind::Galaxy => "galaxy",
            };
            let text: String =
                sqlx::query_scalar("SELECT permissions FROM roles WHERE kind = $1 AND key = $2")
                    .bind(kind)
                    .bind(r.key)
                    .fetch_one(&mut conn)
                    .await
                    .unwrap();
            let want = if r.locked {
                "*".to_owned()
            } else {
                r.perms.names().join(" ")
            };
            assert_eq!(text, want, "{kind} {}", r.key);
        }
        store.close().await;
    }
}
