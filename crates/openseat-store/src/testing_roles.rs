//! Makes a database as a release that holds custom roles would leave it:
//! the column `groups.server_role`, a migration this release does not know,
//! and role keys this release cannot read. For the tests of AC0 (§2 of the
//! design of roles). Behind the feature `testing`.

use crate::HubStore;
use crate::model::Principal;
use crate::repo::{StoreError, StoreResult};
use openseat_types::id::{GroupId, SpaceId, TokenId, UserId};
use sqlx::Row;

/// Where a role key is stored.
#[derive(Clone, Copy, Debug)]
pub enum KeyAt {
    /// `users.role` of a user.
    User(UserId),
    /// `access_rules.role` of the rule of a principal in a space.
    Rule {
        space: SpaceId,
        principal: Principal,
    },
    /// `groups.server_role` of a group: a column only a newer release has.
    GroupRole(GroupId),
}

pub(crate) fn columns(principal: Principal) -> (&'static str, String) {
    match principal {
        Principal::User(id) => ("user", id.to_string()),
        Principal::Group(id) => ("group", id.to_string()),
    }
}

pub(crate) fn failed(e: sqlx::Error) -> StoreError {
    StoreError::Unavailable(format!("the test support failed: {e}"))
}

/// Runs one write on a connection of the pool, in a transaction that may
/// write (a session of the store is read-only unless a transaction says it
/// writes).
pub(crate) async fn writing(
    pool: &sqlx::PgPool,
    query: sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments>,
) -> Result<u64, sqlx::Error> {
    use sqlx::Connection;
    let mut conn = pool.acquire().await?;
    let mut tx = conn.begin_with(crate::postgres::tx::BEGIN_WRITING).await?;
    let done = query.execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(done.rows_affected())
}

fn missing() -> StoreError {
    StoreError::NotFound
}

/// Adds the column `groups.server_role` when it is missing, and records the
/// migration `schema_version + 1` with the serial of this release plus one,
/// as the release of AC2 would. It may be called again.
pub async fn add_newer_schema(store: &HubStore) -> StoreResult<()> {
    let number = HubStore::schema_version() + 1;
    let serial = i64::from(openseat_types::release::SERIAL) + 1;
    match store.pinned() {
        HubStore::Sqlite(s) => {
            let pool = s.writer_pool();
            let have: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pragma_table_info('groups') WHERE name = 'server_role'",
            )
            .fetch_one(pool)
            .await
            .map_err(failed)?;
            if have == 0 {
                sqlx::query("ALTER TABLE groups ADD COLUMN server_role TEXT")
                    .execute(pool)
                    .await
                    .map_err(failed)?;
            }
            sqlx::query(
                "INSERT INTO schema_migrations (number, applied_at, release_serial)
                 VALUES (?, 0, ?) ON CONFLICT (number) DO NOTHING",
            )
            .bind(number)
            .bind(serial)
            .execute(pool)
            .await
            .map_err(failed)?;
            Ok(())
        }
        HubStore::Postgres(s) => {
            let pool = s.pool_for_tests();
            writing(
                pool,
                sqlx::query("ALTER TABLE groups ADD COLUMN IF NOT EXISTS server_role text"),
            )
            .await
            .map_err(failed)?;
            writing(
                pool,
                sqlx::query(
                    "INSERT INTO schema_migrations (number, applied_at, release_serial)
                     VALUES ($1, 0, $2) ON CONFLICT (number) DO NOTHING",
                )
                .bind(number)
                .bind(serial),
            )
            .await
            .map_err(failed)?;
            Ok(())
        }
        HubStore::Following(_) => Err(StoreError::Invalid("a following handle was not pinned")),
    }
}

/// Writes `key` in the role column of `at`, as raw SQL, whatever it holds.
pub async fn write_key(store: &HubStore, at: KeyAt, key: &str) -> StoreResult<()> {
    let changed = match store.pinned() {
        HubStore::Sqlite(s) => {
            let pool = s.writer_pool();
            match at {
                KeyAt::User(id) => sqlx::query("UPDATE users SET role = ? WHERE id = ?")
                    .bind(key)
                    .bind(id.to_string())
                    .execute(pool)
                    .await
                    .map(|d| d.rows_affected()),
                KeyAt::Rule { space, principal } => {
                    let (kind, id) = columns(principal);
                    sqlx::query(
                        "UPDATE access_rules SET role = ?
                         WHERE space_id = ? AND principal_kind = ? AND principal_id = ?",
                    )
                    .bind(key)
                    .bind(space.to_string())
                    .bind(kind)
                    .bind(id)
                    .execute(pool)
                    .await
                    .map(|d| d.rows_affected())
                }
                KeyAt::GroupRole(id) => {
                    sqlx::query("UPDATE groups SET server_role = ? WHERE id = ?")
                        .bind(key)
                        .bind(id.to_string())
                        .execute(pool)
                        .await
                        .map(|d| d.rows_affected())
                }
            }
        }
        HubStore::Postgres(s) => {
            let pool = s.pool_for_tests();
            let query = match at {
                KeyAt::User(id) => sqlx::query("UPDATE users SET role = $1 WHERE id = $2")
                    .bind(key)
                    .bind(id.to_string()),
                KeyAt::Rule { space, principal } => {
                    let (kind, id) = columns(principal);
                    sqlx::query(
                        "UPDATE access_rules SET role = $1
                         WHERE space_id = $2 AND principal_kind = $3 AND principal_id = $4",
                    )
                    .bind(key)
                    .bind(space.to_string())
                    .bind(kind)
                    .bind(id)
                }
                KeyAt::GroupRole(id) => {
                    sqlx::query("UPDATE groups SET server_role = $1 WHERE id = $2")
                        .bind(key)
                        .bind(id.to_string())
                }
            };
            writing(pool, query).await
        }
        HubStore::Following(_) => {
            return Err(StoreError::Invalid("a following handle was not pinned"));
        }
    }
    .map_err(failed)?;
    if changed == 0 { Err(missing()) } else { Ok(()) }
}

/// The text in the role column of `at`, as stored.
pub async fn stored_key(store: &HubStore, at: KeyAt) -> StoreResult<Option<String>> {
    match store.pinned() {
        HubStore::Sqlite(s) => {
            let pool = s.writer_pool();
            let row = match at {
                KeyAt::User(id) => {
                    sqlx::query("SELECT role AS k FROM users WHERE id = ?")
                        .bind(id.to_string())
                        .fetch_optional(pool)
                        .await
                }
                KeyAt::Rule { space, principal } => {
                    let (kind, id) = columns(principal);
                    sqlx::query(
                        "SELECT role AS k FROM access_rules
                         WHERE space_id = ? AND principal_kind = ? AND principal_id = ?",
                    )
                    .bind(space.to_string())
                    .bind(kind)
                    .bind(id)
                    .fetch_optional(pool)
                    .await
                }
                KeyAt::GroupRole(id) => {
                    sqlx::query("SELECT server_role AS k FROM groups WHERE id = ?")
                        .bind(id.to_string())
                        .fetch_optional(pool)
                        .await
                }
            }
            .map_err(failed)?;
            row.map(|r| r.try_get("k").map_err(failed)).transpose()
        }
        HubStore::Postgres(s) => {
            let pool = s.pool_for_tests();
            let row = match at {
                KeyAt::User(id) => {
                    sqlx::query("SELECT role AS k FROM users WHERE id = $1")
                        .bind(id.to_string())
                        .fetch_optional(pool)
                        .await
                }
                KeyAt::Rule { space, principal } => {
                    let (kind, id) = columns(principal);
                    sqlx::query(
                        "SELECT role AS k FROM access_rules
                         WHERE space_id = $1 AND principal_kind = $2 AND principal_id = $3",
                    )
                    .bind(space.to_string())
                    .bind(kind)
                    .bind(id)
                    .fetch_optional(pool)
                    .await
                }
                KeyAt::GroupRole(id) => {
                    sqlx::query("SELECT server_role AS k FROM groups WHERE id = $1")
                        .bind(id.to_string())
                        .fetch_optional(pool)
                        .await
                }
            }
            .map_err(failed)?;
            row.map(|r| r.try_get("k").map_err(failed)).transpose()
        }
        HubStore::Following(_) => Err(StoreError::Invalid("a following handle was not pinned")),
    }
}

/// Sets the stored scopes of a token to `scopes`, as the store writes
/// them: one JSON list of texts.
pub async fn write_token_scopes(
    store: &HubStore,
    token: TokenId,
    scopes: &[&str],
) -> StoreResult<()> {
    let text = serde_json::to_string(scopes).expect("scopes serialise to JSON");
    let changed = match store.pinned() {
        HubStore::Sqlite(s) => sqlx::query("UPDATE tokens SET scopes = ? WHERE id = ?")
            .bind(&text)
            .bind(token.to_string())
            .execute(s.writer_pool())
            .await
            .map(|d| d.rows_affected()),
        HubStore::Postgres(s) => {
            writing(
                s.pool_for_tests(),
                sqlx::query("UPDATE tokens SET scopes = $1 WHERE id = $2")
                    .bind(&text)
                    .bind(token.to_string()),
            )
            .await
        }
        HubStore::Following(_) => {
            return Err(StoreError::Invalid("a following handle was not pinned"));
        }
    }
    .map_err(failed)?;
    if changed == 0 { Err(missing()) } else { Ok(()) }
}

/// Writes one role by raw SQL: not locked, not seeded, revision 1, with no
/// reach and no every-space role. The kind is any text, so that a role of a
/// kind this release does not know can be made.
pub async fn insert_raw_role(
    store: &HubStore,
    kind: &str,
    key: &str,
    name: &str,
    permissions: &str,
) -> StoreResult<()> {
    match store.pinned() {
        HubStore::Sqlite(s) => sqlx::query(
            "INSERT INTO roles (kind, key, name, description, permissions, reach, every_space,
                locked, seeded, revision, created_at, updated_at)
             VALUES (?, ?, ?, '', ?, NULL, NULL, 0, 0, 1, 0, 0)",
        )
        .bind(kind)
        .bind(key)
        .bind(name)
        .bind(permissions)
        .execute(s.writer_pool())
        .await
        .map(|_| ())
        .map_err(failed),
        HubStore::Postgres(s) => writing(
            s.pool_for_tests(),
            sqlx::query(
                "INSERT INTO roles (kind, key, name, description, permissions, reach, every_space,
                    locked, seeded, revision, created_at, updated_at)
                 VALUES ($1, $2, $3, '', $4, NULL, NULL, false, false, 1, 0, 0)",
            )
            .bind(kind)
            .bind(key)
            .bind(name)
            .bind(permissions),
        )
        .await
        .map(|_| ())
        .map_err(failed),
        HubStore::Following(_) => Err(StoreError::Invalid("a following handle was not pinned")),
    }
}

/// The stored text of a role's permissions, as the database holds it.
pub async fn raw_permissions(store: &HubStore, kind: &str, key: &str) -> StoreResult<String> {
    match store.pinned() {
        HubStore::Sqlite(s) => {
            sqlx::query("SELECT permissions AS p FROM roles WHERE kind = ? AND key = ?")
                .bind(kind)
                .bind(key)
                .fetch_one(s.writer_pool())
                .await
                .map_err(failed)?
                .try_get("p")
                .map_err(failed)
        }
        HubStore::Postgres(s) => {
            sqlx::query("SELECT permissions AS p FROM roles WHERE kind = $1 AND key = $2")
                .bind(kind)
                .bind(key)
                .fetch_one(s.pool_for_tests())
                .await
                .map_err(failed)?
                .try_get("p")
                .map_err(failed)
        }
        HubStore::Following(_) => Err(StoreError::Invalid("a following handle was not pinned")),
    }
}

/// Writes `kind` in the kind column of an environment, as raw SQL, whatever
/// it holds: what a newer release would have left.
pub async fn write_environment_kind(
    store: &HubStore,
    id: openseat_types::id::EnvironmentId,
    kind: &str,
) -> StoreResult<()> {
    let changed = match store.pinned() {
        HubStore::Sqlite(s) => sqlx::query("UPDATE environments SET kind = ? WHERE id = ?")
            .bind(kind)
            .bind(id.to_string())
            .execute(s.writer_pool())
            .await
            .map(|d| d.rows_affected()),
        HubStore::Postgres(s) => {
            let query = sqlx::query("UPDATE environments SET kind = $1 WHERE id = $2")
                .bind(kind)
                .bind(id.to_string());
            writing(s.pool_for_tests(), query).await
        }
        HubStore::Following(_) => {
            return Err(StoreError::Invalid("a following handle was not pinned"));
        }
    }
    .map_err(failed)?;
    if changed == 0 { Err(missing()) } else { Ok(()) }
}
