//! Rows of galaxies by raw SQL (§11 of the design of galaxies), for the
//! tests of what the store does not write itself, and migrations 40
//! to 42 taken out again, for the tests of an upgrade. Behind the feature `testing`.

use crate::conformance::schema::Schema;
use crate::model::{Grant, Owner, Principal};
use crate::repo::{StoreError, StoreResult};
use crate::testing_roles::{failed, writing};
use crate::{DatabaseKind, HubStore};
use openseat_types::id::{GalaxyId, GalaxyMemberId, GrantId, SpaceId, UserId, VolumeId};
use sqlx::Row;
use sqlx::error::ErrorKind;
use std::collections::BTreeMap;

/// Where the kind of an owner is stored.
#[derive(Clone, Copy, Debug)]
pub enum OwnerKindAt {
    /// `grants.owner_kind` of a grant.
    Grant(GrantId),
    /// `space_notify.owner_kind` of the notification of a space.
    Notify(SpaceId),
}

/// Takes migrations 40 to 42 out of a SQLite database, for a test that needs
/// one of a release before galaxies. The schema is then the one of migration 39
/// (`undone_it_is_the_schema_of_39`), and the rows of before are as they
/// were. Every space must be an account's. To be run in one piece on one
/// connection, outside a transaction. References are enforced afterwards.
pub const UNDO_ON_SQLITE: &str = r#"
PRAGMA foreign_keys = OFF;
DROP TABLE space_generated_values;
DROP TABLE space_offers;
DROP TABLE volume_former_users;
DROP TABLE volume_mounts;
DROP TABLE galaxy_volumes;
DROP TABLE galaxy_members;
CREATE TABLE spaces_old (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    name TEXT NOT NULL UNIQUE,
    type TEXT NOT NULL,
    kind TEXT NOT NULL,
    title TEXT,
    owner_id TEXT NOT NULL REFERENCES users (id),
    visibility TEXT NOT NULL,
    settings TEXT NOT NULL,
    active_version_id TEXT,
    secrets_revision INTEGER NOT NULL,
    node_id TEXT NOT NULL,
    current_output_id TEXT,
    external_name TEXT,
    external_id INTEGER,
    backend TEXT
) STRICT;
INSERT INTO spaces_old (id, created_at, updated_at, revision, name, type, kind,
    title, owner_id, visibility, settings, active_version_id, secrets_revision,
    node_id, current_output_id, external_name, external_id, backend)
SELECT id, created_at, updated_at, revision, name, type, kind, title, owner_id,
    visibility, settings, active_version_id, secrets_revision, node_id,
    current_output_id, external_name, external_id, backend FROM spaces;
DROP TABLE spaces;
ALTER TABLE spaces_old RENAME TO spaces;
DROP TABLE galaxies;
CREATE INDEX spaces_owner_id ON spaces (owner_id);
CREATE INDEX spaces_backend ON spaces (backend);
CREATE UNIQUE INDEX spaces_external_id ON spaces (external_id);
CREATE UNIQUE INDEX spaces_owner_external_name ON spaces (owner_id, external_name)
    WHERE external_name IS NOT NULL AND external_name <> '';
ALTER TABLE access_rules DROP COLUMN galaxy_bound;
ALTER TABLE grants DROP COLUMN owner_kind;
ALTER TABLE grants DROP COLUMN control_revision;
DROP INDEX space_notify_owner;
ALTER TABLE space_notify DROP COLUMN owner_kind;
DELETE FROM roles WHERE kind = 'galaxy';
ALTER TABLE roles DROP COLUMN space_role;
UPDATE access_revision SET value = value - 1;
DELETE FROM schema_migrations WHERE number IN (40, 41, 42);
PRAGMA foreign_keys = ON;
"#;

/// The same on PostgreSQL.
pub const UNDO_ON_POSTGRES: &str = include_str!("undo_galaxies_postgres.sql");

/// The text of a kind of owner that no release has.
pub const UNKNOWN_KIND: &str = "steward";

const PINNED: StoreError = StoreError::Invalid("a following handle was not pinned");

fn changed(rows: u64) -> StoreResult<()> {
    if rows == 0 {
        Err(StoreError::NotFound)
    } else {
        Ok(())
    }
}

/// Does nothing: the migrations of this release make the schema of galaxies
/// (GX1). The tests of GX0 call it where the schema of the newer release
/// began.
pub async fn add_newer_schema(_store: &HubStore) -> StoreResult<()> {
    Ok(())
}

/// Changes the schema under open handles as the next release may: a column
/// more in each table that a space's reader selects as a whole.
///
/// On SQLite the statements that this handle's connections keep are
/// forgotten: the store itself changes its schema only before it opens
/// them.
pub async fn add_later_columns(store: &HubStore) -> StoreResult<()> {
    const LATER: &str = "ALTER TABLE spaces ADD COLUMN later text;
        ALTER TABLE access_rules ADD COLUMN later text;
        ALTER TABLE grants ADD COLUMN later text;
        ALTER TABLE space_notify ADD COLUMN later text";
    match store.pinned() {
        HubStore::Sqlite(s) => {
            use sqlx::Connection;
            sqlx::raw_sql(LATER)
                .execute(s.writer_pool())
                .await
                .map_err(failed)?;
            for pool in s.pools_for_tests() {
                let mut all = Vec::new();
                for _ in 0..pool.options().get_max_connections() {
                    let mut conn = pool.acquire().await.map_err(failed)?;
                    // A connection learns of the new schema when it runs a
                    // statement, not when it prepares one.
                    sqlx::query("SELECT COUNT(*) FROM spaces")
                        .execute(&mut *conn)
                        .await
                        .map_err(failed)?;
                    conn.clear_cached_statements().await.map_err(failed)?;
                    all.push(conn);
                }
            }
            Ok(())
        }
        HubStore::Postgres(s) => {
            use sqlx::Connection;
            let mut conn = s.pool_for_tests().acquire().await.map_err(failed)?;
            let mut tx = conn
                .begin_with(crate::postgres::tx::BEGIN_WRITING)
                .await
                .map_err(failed)?;
            sqlx::raw_sql(LATER)
                .execute(&mut *tx)
                .await
                .map_err(failed)?;
            tx.commit().await.map_err(failed)
        }
        HubStore::Following(_) => Err(PINNED),
    }
}

/// Takes migrations 40 to 42 out of an open database. The handle is only read by
/// [`rows`] after this; close it and open the database again to upgrade it.
pub async fn undo(store: &HubStore) -> StoreResult<()> {
    match store.pinned() {
        HubStore::Sqlite(s) => {
            let mut conn = s.writer_pool().acquire().await.map_err(failed)?;
            sqlx::raw_sql(UNDO_ON_SQLITE)
                .execute(&mut *conn)
                .await
                .map(|_| ())
                .map_err(failed)
        }
        HubStore::Postgres(s) => {
            use sqlx::Connection;
            let mut conn = s.pool_for_tests().acquire().await.map_err(failed)?;
            let mut tx = conn
                .begin_with(crate::postgres::tx::BEGIN_WRITING)
                .await
                .map_err(failed)?;
            sqlx::raw_sql(UNDO_ON_POSTGRES)
                .execute(&mut *tx)
                .await
                .map_err(failed)?;
            tx.commit().await.map_err(failed)
        }
        HubStore::Following(_) => Err(PINNED),
    }
}

/// The description of the schema as the database has it now.
pub async fn schema(store: &HubStore) -> StoreResult<Schema> {
    match store.pinned() {
        HubStore::Sqlite(s) => crate::sqlite::describe(s.writer_pool()).await,
        HubStore::Postgres(s) => s.schema().await,
        HubStore::Following(_) => Err(PINNED),
    }
}

/// The values of every column of `of`, by table and column: each as text,
/// in the order of the table's primary key. A table without a key is in the
/// order of all its columns.
pub async fn rows(
    store: &HubStore,
    of: &Schema,
) -> StoreResult<BTreeMap<(String, String), Vec<Option<String>>>> {
    let mut found = BTreeMap::new();
    for (name, table) in &of.tables {
        let names: Vec<&str> = table.columns.iter().map(|c| c.name.as_str()).collect();
        let order: Vec<&str> = if table.primary_key.is_empty() {
            names.clone()
        } else {
            table.primary_key.iter().map(String::as_str).collect()
        };
        for column in names {
            let text = |kind| {
                crate::ident::column_as_text(kind, name, column, &order)
                    .expect("the names of a schema")
            };
            let values: Result<Vec<Option<String>>, sqlx::Error> = match store.pinned() {
                HubStore::Sqlite(s) => crate::ident::sqlite(&text(DatabaseKind::Sqlite))
                    .fetch_all(s.writer_pool())
                    .await
                    .map_err(failed)?
                    .iter()
                    .map(|row| row.try_get("value"))
                    .collect(),
                HubStore::Postgres(s) => crate::ident::pg(&text(DatabaseKind::Postgres))
                    .fetch_all(s.pool_for_tests())
                    .await
                    .map_err(failed)?
                    .iter()
                    .map(|row| row.try_get("value"))
                    .collect(),
                HubStore::Following(_) => return Err(PINNED),
            };
            found.insert((name.clone(), column.to_owned()), values.map_err(failed)?);
        }
    }
    Ok(found)
}

/// How many rows of the database refer to a row that is not there. Always 0
/// on PostgreSQL, which checks every reference itself.
pub async fn broken_references(store: &HubStore) -> StoreResult<usize> {
    match store.pinned() {
        HubStore::Sqlite(s) => sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(s.writer_pool())
            .await
            .map(|rows| rows.len())
            .map_err(failed),
        HubStore::Postgres(_) => Ok(0),
        HubStore::Following(_) => Err(PINNED),
    }
}

/// What the database itself says of a raw write that it refuses.
fn refused(e: sqlx::Error) -> ErrorKind {
    match e {
        sqlx::Error::Database(e) => e.kind(),
        other => panic!("the test support failed: {other}"),
    }
}

/// Inserts a space by raw SQL, with these owners and this name and number
/// of a Connect item, and answers what the database says.
pub async fn insert_raw_space(
    store: &HubStore,
    name: &str,
    (owner, galaxy): (Option<UserId>, Option<GalaxyId>),
    external: Option<(&str, i64)>,
) -> Result<SpaceId, ErrorKind> {
    let id = SpaceId::new();
    let (owner, galaxy) = (owner.map(|o| o.to_string()), galaxy.map(|g| g.to_string()));
    let (external_name, external_id) = external.unzip();
    match store.pinned() {
        HubStore::Sqlite(s) => sqlx::query(
            "INSERT INTO spaces (id, created_at, updated_at, revision, name, type, kind,
                owner_id, galaxy_id, visibility, settings, secrets_revision, node_id,
                external_name, external_id)
             VALUES (?, 0, 0, 1, ?, '', '', ?, ?, 'private', '{}', 0, 'node-1', ?, ?)",
        )
        .bind(id.to_string())
        .bind(name)
        .bind(owner)
        .bind(galaxy)
        .bind(external_name)
        .bind(external_id)
        .execute(s.writer_pool())
        .await
        .map(|_| ()),
        HubStore::Postgres(s) => writing(
            s.pool_for_tests(),
            sqlx::query(
                "INSERT INTO spaces (id, created_at, updated_at, revision, name, type, kind,
                    owner_id, galaxy_id, visibility, settings, secrets_revision, node_id,
                    external_name, external_id)
                 VALUES ($1, 0, 0, 1, $2, '', '', $3, $4, 'private', '{}', 0, 'node-1', $5, $6)",
            )
            .bind(id.to_string())
            .bind(name)
            .bind(owner)
            .bind(galaxy)
            .bind(external_name)
            .bind(external_id),
        )
        .await
        .map(|_| ()),
        HubStore::Following(_) => panic!("{PINNED}"),
    }
    .map_err(refused)?;
    Ok(id)
}

/// Writes both columns of a space's owner by raw SQL, and answers what the
/// database says. [`write_owners`] goes past the schema's own rule.
pub async fn update_raw_owners(
    store: &HubStore,
    space: SpaceId,
    (owner, galaxy): (Option<UserId>, Option<GalaxyId>),
) -> Result<(), ErrorKind> {
    let (owner, galaxy) = (owner.map(|o| o.to_string()), galaxy.map(|g| g.to_string()));
    match store.pinned() {
        HubStore::Sqlite(s) => {
            sqlx::query("UPDATE spaces SET owner_id = ?, galaxy_id = ? WHERE id = ?")
                .bind(owner)
                .bind(galaxy)
                .bind(space.to_string())
                .execute(s.writer_pool())
                .await
                .map(|_| ())
        }
        HubStore::Postgres(s) => writing(
            s.pool_for_tests(),
            sqlx::query("UPDATE spaces SET owner_id = $1, galaxy_id = $2 WHERE id = $3")
                .bind(owner)
                .bind(galaxy)
                .bind(space.to_string()),
        )
        .await
        .map(|_| ()),
        HubStore::Following(_) => panic!("{PINNED}"),
    }
    .map_err(refused)
}

/// Stores a galaxy without members.
pub async fn insert_galaxy(store: &HubStore, id: GalaxyId, name: &str) -> StoreResult<()> {
    match store.pinned() {
        HubStore::Sqlite(s) => sqlx::query(
            "INSERT INTO galaxies (id, created_at, updated_at, revision, name, title,
                description, settings, bounds, control_revision)
             VALUES (?, 0, 0, 1, ?, '', '', '{}', '{}', 1)",
        )
        .bind(id.to_string())
        .bind(name)
        .execute(s.writer_pool())
        .await
        .map(|_| ()),
        HubStore::Postgres(s) => writing(
            s.pool_for_tests(),
            sqlx::query(
                "INSERT INTO galaxies (id, created_at, updated_at, revision, name, title,
                    description, settings, bounds, control_revision)
                 VALUES ($1, 0, 0, 1, $2, '', '', '{}', '{}', 1)",
            )
            .bind(id.to_string())
            .bind(name),
        )
        .await
        .map(|_| ()),
        HubStore::Following(_) => return Err(PINNED),
    }
    .map_err(failed)
}

/// Makes the principal a member of the galaxy with the role of this key, or
/// ends its membership with `None`. The role is not checked.
pub async fn write_member(
    store: &HubStore,
    galaxy: GalaxyId,
    principal: Principal,
    role: Option<&str>,
) -> StoreResult<()> {
    let (kind, principal_id) = crate::testing_roles::columns(principal);
    let id = GalaxyMemberId::new().to_string();
    let galaxy = galaxy.to_string();
    let direct_owner = kind == "user" && role == Some("owner");
    match store.pinned() {
        HubStore::Sqlite(s) => {
            let pool = s.writer_pool();
            sqlx::query(
                "DELETE FROM galaxy_members
                 WHERE galaxy_id = ? AND principal_kind = ? AND principal_id = ?",
            )
            .bind(&galaxy)
            .bind(kind)
            .bind(&principal_id)
            .execute(pool)
            .await
            .map_err(failed)?;
            let Some(role) = role else { return Ok(()) };
            sqlx::query(
                "INSERT INTO galaxy_members (id, created_at, updated_at, revision, galaxy_id,
                    principal_kind, principal_id, role, direct_owner)
                 VALUES (?, 0, 0, 1, ?, ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(galaxy)
            .bind(kind)
            .bind(principal_id)
            .bind(role)
            .bind(direct_owner)
            .execute(pool)
            .await
            .map(|_| ())
            .map_err(failed)
        }
        HubStore::Postgres(s) => {
            let pool = s.pool_for_tests();
            writing(
                pool,
                sqlx::query(
                    "DELETE FROM galaxy_members
                     WHERE galaxy_id = $1 AND principal_kind = $2 AND principal_id = $3",
                )
                .bind(galaxy.clone())
                .bind(kind)
                .bind(principal_id.clone()),
            )
            .await
            .map_err(failed)?;
            let Some(role) = role else { return Ok(()) };
            writing(
                pool,
                sqlx::query(
                    "INSERT INTO galaxy_members (id, created_at, updated_at, revision, galaxy_id,
                        principal_kind, principal_id, role, direct_owner)
                     VALUES ($1, 0, 0, 1, $2, $3, $4, $5, $6)",
                )
                .bind(id)
                .bind(galaxy)
                .bind(kind)
                .bind(principal_id)
                .bind(role.to_owned())
                .bind(direct_owner),
            )
            .await
            .map(|_| ())
            .map_err(failed)
        }
        HubStore::Following(_) => Err(PINNED),
    }
}

/// Makes the space the galaxy's: `owner_id` null and `galaxy_id` set, as
/// raw SQL. The space reads as `Owner::Galaxy(galaxy)`.
pub async fn give_to_galaxy(store: &HubStore, space: SpaceId, galaxy: GalaxyId) -> StoreResult<()> {
    write_owners(store, space, None, Some(galaxy)).await
}

/// Writes both columns of a space's owner, as raw SQL, also where the
/// schema's own rule refuses the row. With both or neither the space
/// reads as `Owner::Unknown`; with `owner` alone it is personal again.
pub async fn write_owners(
    store: &HubStore,
    space: SpaceId,
    owner: Option<UserId>,
    galaxy: Option<GalaxyId>,
) -> StoreResult<()> {
    let (owner, galaxy) = (owner.map(|o| o.to_string()), galaxy.map(|g| g.to_string()));
    let broken = owner.is_some() == galaxy.is_some();
    match store.pinned() {
        HubStore::Sqlite(s) => {
            let mut conn = s.writer_pool().acquire().await.map_err(failed)?;
            sqlx::query("PRAGMA ignore_check_constraints = ON")
                .execute(&mut *conn)
                .await
                .map_err(failed)?;
            let done = sqlx::query("UPDATE spaces SET owner_id = ?, galaxy_id = ? WHERE id = ?")
                .bind(owner)
                .bind(galaxy)
                .bind(space.to_string())
                .execute(&mut *conn)
                .await;
            sqlx::query("PRAGMA ignore_check_constraints = OFF")
                .execute(&mut *conn)
                .await
                .map_err(failed)?;
            changed(done.map_err(failed)?.rows_affected())
        }
        HubStore::Postgres(s) => {
            let pool = s.pool_for_tests();
            if broken {
                writing(
                    pool,
                    sqlx::query("ALTER TABLE spaces DROP CONSTRAINT IF EXISTS spaces_one_owner"),
                )
                .await
                .map_err(failed)?;
            }
            let rows = writing(
                pool,
                sqlx::query("UPDATE spaces SET owner_id = $1, galaxy_id = $2 WHERE id = $3")
                    .bind(owner)
                    .bind(galaxy)
                    .bind(space.to_string()),
            )
            .await
            .map_err(failed)?;
            changed(rows)
        }
        HubStore::Following(_) => Err(PINNED),
    }
}

/// Runs `act` while the space goes to `owner`, as raw SQL: what `act` reads
/// first is the owner of before, and what it writes to the space waits until
/// the space has gone.
pub async fn gone_meanwhile<T>(
    store: &HubStore,
    space: SpaceId,
    owner: Owner,
    act: impl Future<Output = T>,
) -> StoreResult<T> {
    const WAIT: std::time::Duration = std::time::Duration::from_millis(700);
    let user = owner.user().map(|o| o.to_string());
    let galaxy = owner.galaxy().map(|g| g.to_string());
    let space = space.to_string();
    match store.pinned() {
        HubStore::Sqlite(s) => {
            let mut tx = s
                .writer_pool()
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(failed)?;
            sqlx::query("UPDATE spaces SET owner_id = ?, galaxy_id = ? WHERE id = ?")
                .bind(user)
                .bind(galaxy)
                .bind(space)
                .execute(&mut *tx)
                .await
                .map_err(failed)?;
            let (done, gone) = tokio::join!(act, async {
                tokio::time::sleep(WAIT).await;
                tx.commit().await
            });
            gone.map_err(failed).map(|()| done)
        }
        HubStore::Postgres(s) => {
            let mut tx = s
                .pool_for_tests()
                .begin_with(crate::postgres::tx::BEGIN_WRITING)
                .await
                .map_err(failed)?;
            sqlx::query("UPDATE spaces SET owner_id = $1, galaxy_id = $2 WHERE id = $3")
                .bind(user)
                .bind(galaxy)
                .bind(space)
                .execute(&mut *tx)
                .await
                .map_err(failed)?;
            let (done, gone) = tokio::join!(act, async {
                tokio::time::sleep(WAIT).await;
                tx.commit().await
            });
            gone.map_err(failed).map(|()| done)
        }
        HubStore::Following(_) => Err(PINNED),
    }
}

/// Marks a stored rule as bound to the galaxy of its space.
pub async fn bind_rule(store: &HubStore, space: SpaceId, principal: Principal) -> StoreResult<()> {
    let (kind, id) = crate::testing_roles::columns(principal);
    let rows = match store.pinned() {
        HubStore::Sqlite(s) => sqlx::query(
            "UPDATE access_rules SET galaxy_bound = 1
             WHERE space_id = ? AND principal_kind = ? AND principal_id = ?",
        )
        .bind(space.to_string())
        .bind(kind)
        .bind(id)
        .execute(s.writer_pool())
        .await
        .map(|d| d.rows_affected()),
        HubStore::Postgres(s) => {
            writing(
                s.pool_for_tests(),
                sqlx::query(
                    "UPDATE access_rules SET galaxy_bound = true
                     WHERE space_id = $1 AND principal_kind = $2 AND principal_id = $3",
                )
                .bind(space.to_string())
                .bind(kind)
                .bind(id),
            )
            .await
        }
        HubStore::Following(_) => return Err(PINNED),
    };
    changed(rows.map_err(failed)?)
}

/// Writes the kind of a recorded owner, whatever text it is. `owner_id`
/// stays as it is: with the kind `galaxy` it is read as a galaxy's id.
pub async fn write_owner_kind(store: &HubStore, at: OwnerKindAt, kind: &str) -> StoreResult<()> {
    let rows = match store.pinned() {
        HubStore::Sqlite(s) => match at {
            OwnerKindAt::Grant(id) => sqlx::query("UPDATE grants SET owner_kind = ? WHERE id = ?")
                .bind(kind)
                .bind(id.to_string()),
            OwnerKindAt::Notify(id) => {
                sqlx::query("UPDATE space_notify SET owner_kind = ? WHERE space_id = ?")
                    .bind(kind)
                    .bind(id.to_string())
            }
        }
        .execute(s.writer_pool())
        .await
        .map(|d| d.rows_affected()),
        HubStore::Postgres(s) => {
            let query = match at {
                OwnerKindAt::Grant(id) => {
                    sqlx::query("UPDATE grants SET owner_kind = $1 WHERE id = $2")
                        .bind(kind)
                        .bind(id.to_string())
                }
                OwnerKindAt::Notify(id) => {
                    sqlx::query("UPDATE space_notify SET owner_kind = $1 WHERE space_id = $2")
                        .bind(kind)
                        .bind(id.to_string())
                }
            };
            writing(s.pool_for_tests(), query).await
        }
        HubStore::Following(_) => return Err(PINNED),
    };
    changed(rows.map_err(failed)?)
}

/// Writes the space role that a role gives on its galaxy's spaces.
pub async fn write_space_role(
    store: &HubStore,
    kind: &str,
    key: &str,
    space_role: &str,
) -> StoreResult<()> {
    let rows = match store.pinned() {
        HubStore::Sqlite(s) => {
            sqlx::query("UPDATE roles SET space_role = ? WHERE kind = ? AND key = ?")
                .bind(space_role)
                .bind(kind)
                .bind(key)
                .execute(s.writer_pool())
                .await
                .map(|d| d.rows_affected())
        }
        HubStore::Postgres(s) => {
            writing(
                s.pool_for_tests(),
                sqlx::query("UPDATE roles SET space_role = $1 WHERE kind = $2 AND key = $3")
                    .bind(space_role)
                    .bind(kind)
                    .bind(key),
            )
            .await
        }
        HubStore::Following(_) => return Err(PINNED),
    };
    changed(rows.map_err(failed)?)
}

/// Stores a grant as it is, as raw SQL: with any owner, and without asking
/// whether the integration is attached or the viewer is connected. It reads
/// back equal to `grant`, so that a grant whose owner is its space's can be
/// made for a galaxy's space and for one whose owner is unknown. The user,
/// the space and the integration must be stored.
pub async fn insert_grant(store: &HubStore, grant: &Grant) -> StoreResult<()> {
    let (kind, owner) = match grant.owner {
        Owner::User(id) => ("user", id.to_string()),
        Owner::Galaxy(id) => ("galaxy", id.to_string()),
        Owner::Unknown => (UNKNOWN_KIND, GalaxyId::new().to_string()),
    };
    let scopes = serde_json::to_string(&grant.granted_scopes).expect("texts serialise");
    match store.pinned() {
        HubStore::Sqlite(s) => sqlx::query(
            "INSERT INTO grants (id, created_at, updated_at, revision, user_id, space_id,
                integration_id, account_id, granted_scopes, owner_id, granted_at, last_used_at,
                owner_kind, control_revision)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(grant.id.to_string())
        .bind(grant.created_at)
        .bind(grant.updated_at)
        .bind(grant.revision)
        .bind(grant.user_id.to_string())
        .bind(grant.space_id.to_string())
        .bind(grant.integration_id.to_string())
        .bind(&grant.account_id)
        .bind(scopes)
        .bind(owner)
        .bind(grant.granted_at)
        .bind(grant.last_used_at)
        .bind(kind)
        .bind(grant.control_revision)
        .execute(s.writer_pool())
        .await
        .map(|_| ()),
        HubStore::Postgres(s) => writing(
            s.pool_for_tests(),
            sqlx::query(
                "INSERT INTO grants (id, created_at, updated_at, revision, user_id, space_id,
                    integration_id, account_id, granted_scopes, owner_id, granted_at,
                    last_used_at, owner_kind, control_revision)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
            )
            .bind(grant.id.to_string())
            .bind(grant.created_at)
            .bind(grant.updated_at)
            .bind(grant.revision)
            .bind(grant.user_id.to_string())
            .bind(grant.space_id.to_string())
            .bind(grant.integration_id.to_string())
            .bind(&grant.account_id)
            .bind(scopes)
            .bind(owner)
            .bind(grant.granted_at)
            .bind(grant.last_used_at)
            .bind(kind)
            .bind(grant.control_revision),
        )
        .await
        .map(|_| ()),
        HubStore::Following(_) => return Err(PINNED),
    }
    .map_err(failed)
}

/// How many rows name the principal as a member, whether or not it exists:
/// no read of the store shows the row of one that is gone.
pub async fn count_raw_members(store: &HubStore, principal: Principal) -> StoreResult<i64> {
    let (kind, id) = crate::testing_roles::columns(principal);
    match store.pinned() {
        HubStore::Sqlite(s) => sqlx::query_scalar(
            "SELECT COUNT(*) FROM galaxy_members WHERE principal_kind = ? AND principal_id = ?",
        )
        .bind(kind)
        .bind(id)
        .fetch_one(s.writer_pool())
        .await
        .map_err(failed),
        HubStore::Postgres(s) => sqlx::query_scalar(
            "SELECT COUNT(*) FROM galaxy_members WHERE principal_kind = $1 AND principal_id = $2",
        )
        .bind(kind)
        .bind(id)
        .fetch_one(s.pool_for_tests())
        .await
        .map_err(failed),
        HubStore::Following(_) => Err(PINNED),
    }
}

/// Stores a volume of the galaxy as raw SQL, and answers its id.
pub async fn insert_raw_volume(
    store: &HubStore,
    galaxy: GalaxyId,
    name: &str,
    state: &str,
    quota: i64,
) -> StoreResult<VolumeId> {
    let id = VolumeId::new();
    let row = id.to_string();
    match store.pinned() {
        HubStore::Sqlite(s) => sqlx::query(
            "INSERT INTO galaxy_volumes (id, created_at, updated_at, revision, galaxy_id, name,
                kind, quota_bytes, method, shared_writers, state)
             VALUES (?, 0, 0, 1, ?, ?, 'process', ?, 'measured', 0, ?)",
        )
        .bind(row)
        .bind(galaxy.to_string())
        .bind(name)
        .bind(quota)
        .bind(state)
        .execute(s.writer_pool())
        .await
        .map(|_| ()),
        HubStore::Postgres(s) => writing(
            s.pool_for_tests(),
            sqlx::query(
                "INSERT INTO galaxy_volumes (id, created_at, updated_at, revision, galaxy_id,
                    name, kind, quota_bytes, method, shared_writers, state)
                 VALUES ($1, 0, 0, 1, $2, $3, 'process', $4, 'measured', false, $5)",
            )
            .bind(row)
            .bind(galaxy.to_string())
            .bind(name)
            .bind(quota)
            .bind(state),
        )
        .await
        .map(|_| ()),
        HubStore::Following(_) => return Err(PINNED),
    }
    .map_err(failed)?;
    Ok(id)
}

/// Mounts a volume in a space as raw SQL.
pub async fn insert_raw_mount(
    store: &HubStore,
    volume: VolumeId,
    space: SpaceId,
    path: &str,
) -> StoreResult<()> {
    match store.pinned() {
        HubStore::Sqlite(s) => sqlx::query(
            "INSERT INTO volume_mounts (volume_id, space_id, created_at, updated_at, revision,
                path, read_only)
             VALUES (?, ?, 0, 0, 1, ?, 0)",
        )
        .bind(volume.to_string())
        .bind(space.to_string())
        .bind(path)
        .execute(s.writer_pool())
        .await
        .map(|_| ()),
        HubStore::Postgres(s) => writing(
            s.pool_for_tests(),
            sqlx::query(
                "INSERT INTO volume_mounts (volume_id, space_id, created_at, updated_at,
                    revision, path, read_only)
                 VALUES ($1, $2, 0, 0, 1, $3, false)",
            )
            .bind(volume.to_string())
            .bind(space.to_string())
            .bind(path),
        )
        .await
        .map(|_| ()),
        HubStore::Following(_) => return Err(PINNED),
    }
    .map_err(failed)
}

/// The paths of the mounts that name a space, whether or not it exists.
pub async fn raw_mounts(store: &HubStore, space: SpaceId) -> StoreResult<Vec<String>> {
    match store.pinned() {
        HubStore::Sqlite(s) => {
            sqlx::query_scalar("SELECT path FROM volume_mounts WHERE space_id = ? ORDER BY path")
                .bind(space.to_string())
                .fetch_all(s.writer_pool())
                .await
                .map_err(failed)
        }
        HubStore::Postgres(s) => {
            sqlx::query_scalar("SELECT path FROM volume_mounts WHERE space_id = $1 ORDER BY path")
                .bind(space.to_string())
                .fetch_all(s.pool_for_tests())
                .await
                .map_err(failed)
        }
        HubStore::Following(_) => Err(PINNED),
    }
}

/// Takes the space's rules with the role `viewer` away, and says it to nobody.
pub async fn remove_viewers(store: &HubStore, space: SpaceId) -> StoreResult<()> {
    let rows = match store.pinned() {
        HubStore::Sqlite(s) => {
            sqlx::query("DELETE FROM access_rules WHERE space_id = ? AND role = 'viewer'")
                .bind(space.to_string())
                .execute(s.writer_pool())
                .await
                .map(|d| d.rows_affected())
        }
        HubStore::Postgres(s) => {
            writing(
                s.pool_for_tests(),
                sqlx::query("DELETE FROM access_rules WHERE space_id = $1 AND role = 'viewer'")
                    .bind(space.to_string()),
            )
            .await
        }
        HubStore::Following(_) => return Err(PINNED),
    };
    changed(rows.map_err(failed)?)
}

/// The tables whose rows a build older than migration 42 deletes with a
/// space, in its order; the space's own row is deleted after them.
const DELETED_BEFORE_42: [&str; 18] = [
    "addresses",
    "sources",
    "grants",
    "space_integrations",
    "space_hub",
    "stray_units",
    "schedules",
    "space_mail",
    "mail_outbox",
    "space_hooks",
    "notify_outbox",
    "space_notify",
    "mail_counts",
    "foreign_bundles",
    "variant_outputs",
    "variants_gone",
    "space_offers",
    "volume_mounts",
];

/// Deletes a space as a build older than migration 42 does: with the same
/// statements, none of which names `space_generated_values`.
pub async fn delete_space_as_before_42(store: &HubStore, space: SpaceId) -> StoreResult<()> {
    let space = space.to_string();
    let of_tables = |mark: &str| {
        let mut texts: Vec<String> = DELETED_BEFORE_42
            .iter()
            .map(|table| format!("DELETE FROM {table} WHERE space_id = {mark}"))
            .collect();
        texts.push(format!("DELETE FROM spaces WHERE id = {mark}"));
        texts
    };
    let mut rows = 0;
    match store.pinned() {
        HubStore::Sqlite(s) => {
            let mut tx = s.writer_pool().begin().await.map_err(failed)?;
            for text in of_tables("?") {
                rows = sqlx::query(&text)
                    .bind(&space)
                    .execute(&mut *tx)
                    .await
                    .map_err(failed)?
                    .rows_affected();
            }
            tx.commit().await.map_err(failed)?;
        }
        HubStore::Postgres(s) => {
            let mut tx = s
                .pool_for_tests()
                .begin_with(crate::postgres::tx::BEGIN_WRITING)
                .await
                .map_err(failed)?;
            for text in of_tables("$1") {
                rows = sqlx::query(&text)
                    .bind(&space)
                    .execute(&mut *tx)
                    .await
                    .map_err(failed)?
                    .rows_affected();
            }
            tx.commit().await.map_err(failed)?;
        }
        HubStore::Following(_) => return Err(PINNED),
    }
    changed(rows)
}

/// Leaves the attachment of a space unreadable: who attached it is no id.
pub async fn break_attachment(store: &HubStore, space: SpaceId) -> StoreResult<()> {
    let rows = match store.pinned() {
        HubStore::Sqlite(s) => {
            sqlx::query("UPDATE space_integrations SET attached_by = 'nobody' WHERE space_id = ?")
                .bind(space.to_string())
                .execute(s.writer_pool())
                .await
                .map(|d| d.rows_affected())
        }
        HubStore::Postgres(s) => {
            writing(
                s.pool_for_tests(),
                sqlx::query(
                    "UPDATE space_integrations SET attached_by = 'nobody' WHERE space_id = $1",
                )
                .bind(space.to_string()),
            )
            .await
        }
        HubStore::Following(_) => return Err(PINNED),
    };
    changed(rows.map_err(failed)?)
}

/// Gives the space a container id that is no id: a read of it fails, and
/// nothing else of the space does.
pub async fn break_container_uid(store: &HubStore, space: SpaceId) -> StoreResult<()> {
    let rows =
        match store.pinned() {
            HubStore::Sqlite(s) => sqlx::query(
                "INSERT INTO container_uids (uid, space_id, state) VALUES (-1, ?, 'in_use')",
            )
            .bind(space.to_string())
            .execute(s.writer_pool())
            .await
            .map(|d| d.rows_affected()),
            HubStore::Postgres(s) => writing(
                s.pool_for_tests(),
                sqlx::query(
                    "INSERT INTO container_uids (uid, space_id, state) VALUES (-1, $1, 'in_use')",
                )
                .bind(space.to_string()),
            )
            .await,
            HubStore::Following(_) => return Err(PINNED),
        };
    changed(rows.map_err(failed)?)
}

/// Records the backend as one of this kind, for a backend of a test.
pub async fn write_backend_kind(store: &HubStore, name: &str, kind: &str) -> StoreResult<()> {
    let rows = match store.pinned() {
        HubStore::Sqlite(s) => sqlx::query("UPDATE backends SET kind = ? WHERE name = ?")
            .bind(kind)
            .bind(name)
            .execute(s.writer_pool())
            .await
            .map(|d| d.rows_affected()),
        HubStore::Postgres(s) => {
            writing(
                s.pool_for_tests(),
                sqlx::query("UPDATE backends SET kind = $1 WHERE name = $2")
                    .bind(kind)
                    .bind(name),
            )
            .await
        }
        HubStore::Following(_) => return Err(PINNED),
    };
    changed(rows.map_err(failed)?)
}

/// Makes the version the active one of its space, with an instance of it on
/// a node that no member is.
pub async fn write_running(
    store: &HubStore,
    space: SpaceId,
    version: openseat_types::id::VersionId,
) -> StoreResult<()> {
    let (space, version) = (space.to_string(), version.to_string());
    match store.pinned() {
        HubStore::Sqlite(s) => {
            for made in [
                sqlx::query("UPDATE spaces SET active_version_id = ?2 WHERE id = ?1"),
                sqlx::query(
                    "INSERT INTO placement_entries
                    (space_id, owner_kind, owner_id, version_id, wanted, count)
                 VALUES (?1, 'node', 'another', ?2, 1, 1)",
                ),
            ] {
                let done = made.bind(&space).bind(&version);
                let done = done.execute(s.writer_pool()).await.map_err(failed)?;
                changed(done.rows_affected())?;
            }
        }
        HubStore::Postgres(s) => {
            for made in [
                sqlx::query("UPDATE spaces SET active_version_id = $2 WHERE id = $1"),
                sqlx::query(
                    "INSERT INTO placement_entries
                    (space_id, owner_kind, owner_id, version_id, wanted, count)
                 VALUES ($1, 'node', 'another', $2, 1, 1)",
                ),
            ] {
                let done = made.bind(&space).bind(&version);
                let done = writing(s.pool_for_tests(), done).await.map_err(failed)?;
                changed(done)?;
            }
        }
        HubStore::Following(_) => return Err(PINNED),
    }
    Ok(())
}

/// From now on each change of a volume's quota is followed at once by another
/// change of the volume, as when somebody else came in between.
pub async fn change_after_each_quota(store: &HubStore) -> StoreResult<()> {
    match store.pinned() {
        HubStore::Sqlite(s) => {
            let made = sqlx::query(
                "CREATE TRIGGER after_each_quota AFTER UPDATE ON galaxy_volumes
                 WHEN NEW.quota_bytes <> OLD.quota_bytes
                 BEGIN
                     UPDATE galaxy_volumes SET revision = revision + 1 WHERE id = NEW.id;
                 END",
            );
            let done = made.execute(s.writer_pool()).await;
            done.map_err(failed)?;
        }
        HubStore::Postgres(s) => {
            for made in [
                sqlx::query(
                    "CREATE FUNCTION after_each_quota() RETURNS trigger LANGUAGE plpgsql AS
                 'BEGIN
                     UPDATE galaxy_volumes SET revision = revision + 1 WHERE id = NEW.id;
                     RETURN NULL;
                 END'",
                ),
                sqlx::query(
                    "CREATE TRIGGER after_each_quota AFTER UPDATE ON galaxy_volumes
                 FOR EACH ROW WHEN (NEW.quota_bytes <> OLD.quota_bytes)
                 EXECUTE FUNCTION after_each_quota()",
                ),
            ] {
                let done = writing(s.pool_for_tests(), made).await;
                done.map_err(failed)?;
            }
        }
        HubStore::Following(_) => return Err(PINNED),
    }
    Ok(())
}

/// The row of a space held by another writer, until it is dropped.
pub struct HeldSpace {
    _tx: Box<dyn Send>,
}

/// Holds the row of the space, so that every other write of it waits. On
/// SQLite every write waits. Reads go on.
pub async fn hold_space(store: &HubStore, space: SpaceId) -> StoreResult<HeldSpace> {
    let tx: Box<dyn Send> = match store.pinned() {
        HubStore::Sqlite(s) => Box::new(s.writer_pool().begin().await.map_err(failed)?),
        HubStore::Postgres(s) => {
            let begin = crate::postgres::tx::BEGIN_WRITING;
            let begun = s.pool_for_tests().begin_with(begin).await;
            let mut tx = begun.map_err(failed)?;
            sqlx::query("SELECT id FROM spaces WHERE id = $1 FOR UPDATE")
                .bind(space.to_string())
                .fetch_one(&mut *tx)
                .await
                .map_err(failed)?;
            Box::new(tx)
        }
        HubStore::Following(_) => return Err(PINNED),
    };
    Ok(HeldSpace { _tx: tx })
}
