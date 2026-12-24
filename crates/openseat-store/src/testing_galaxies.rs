//! Makes a database as a release that has galaxies would leave it: the
//! tables and columns of §11 of the design of galaxies, and the rows a
//! release before them meets there. For the tests of piece GX0. Behind the
//! feature `testing`.
//!
//! The seeded galaxy roles are not made: `testing_roles::insert_raw_role`
//! makes a role of the kind `galaxy` where a test needs one.

use crate::HubStore;
use crate::model::{Grant, Owner, Principal};
use crate::repo::{StoreError, StoreResult};
use crate::testing_roles::{failed, writing};
use openseat_types::id::{GalaxyId, GrantId, SpaceId, UserId};

/// Where the kind of an owner is stored.
#[derive(Clone, Copy, Debug)]
pub enum OwnerKindAt {
    /// `grants.owner_kind` of a grant.
    Grant(GrantId),
    /// `space_notify.owner_kind` of the notification of a space.
    Notify(SpaceId),
}

const SQLITE_SCHEMA: &str = r#"
CREATE TABLE galaxies (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    name TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    description TEXT NOT NULL,
    settings TEXT NOT NULL,
    bounds TEXT NOT NULL,
    control_revision INTEGER NOT NULL
) STRICT;
CREATE TABLE galaxy_members (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    galaxy_id TEXT NOT NULL REFERENCES galaxies (id),
    principal_kind TEXT NOT NULL,
    principal_id TEXT NOT NULL,
    role TEXT NOT NULL,
    direct_owner INTEGER NOT NULL,
    UNIQUE (galaxy_id, principal_kind, principal_id)
) STRICT;
CREATE INDEX galaxy_members_principal ON galaxy_members (principal_kind, principal_id);
CREATE TABLE galaxy_volumes (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    galaxy_id TEXT NOT NULL REFERENCES galaxies (id),
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    backend TEXT,
    quota_bytes INTEGER NOT NULL,
    method TEXT NOT NULL,
    shared_writers INTEGER NOT NULL,
    state TEXT NOT NULL,
    group_id INTEGER,
    project_id INTEGER,
    used_bytes INTEGER,
    unshared_files INTEGER,
    measured_at INTEGER,
    delete_after INTEGER,
    UNIQUE (galaxy_id, name)
) STRICT;
CREATE INDEX galaxy_volumes_state ON galaxy_volumes (state);
CREATE TABLE volume_mounts (
    volume_id TEXT NOT NULL REFERENCES galaxy_volumes (id),
    space_id TEXT NOT NULL REFERENCES spaces (id),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    path TEXT NOT NULL,
    read_only INTEGER NOT NULL,
    PRIMARY KEY (volume_id, space_id),
    UNIQUE (space_id, path)
) STRICT;
CREATE INDEX volume_mounts_space_id ON volume_mounts (space_id);
CREATE TABLE space_offers (
    space_id TEXT PRIMARY KEY NOT NULL REFERENCES spaces (id),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    to_user TEXT NOT NULL REFERENCES users (id),
    by_user TEXT NOT NULL,
    expires_at INTEGER NOT NULL
) STRICT;
CREATE INDEX space_offers_to_user ON space_offers (to_user);
CREATE TABLE spaces_new (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    name TEXT NOT NULL UNIQUE,
    type TEXT NOT NULL,
    kind TEXT NOT NULL,
    title TEXT,
    owner_id TEXT REFERENCES users (id),
    galaxy_id TEXT REFERENCES galaxies (id),
    visibility TEXT NOT NULL,
    settings TEXT NOT NULL,
    active_version_id TEXT,
    secrets_revision INTEGER NOT NULL,
    node_id TEXT NOT NULL,
    current_output_id TEXT,
    external_name TEXT,
    external_id INTEGER,
    backend TEXT,
    CHECK ((owner_id IS NULL) <> (galaxy_id IS NULL))
) STRICT;
INSERT INTO spaces_new (id, created_at, updated_at, revision, name, type, kind,
    title, owner_id, galaxy_id, visibility, settings, active_version_id,
    secrets_revision, node_id, current_output_id, external_name, external_id, backend)
SELECT id, created_at, updated_at, revision, name, type, kind, title, owner_id, NULL,
    visibility, settings, active_version_id, secrets_revision, node_id,
    current_output_id, external_name, external_id, backend FROM spaces;
DROP TABLE spaces;
ALTER TABLE spaces_new RENAME TO spaces;
CREATE INDEX spaces_owner_id ON spaces (owner_id);
CREATE INDEX spaces_galaxy_id ON spaces (galaxy_id);
CREATE INDEX spaces_backend ON spaces (backend);
CREATE UNIQUE INDEX spaces_external_id ON spaces (external_id);
CREATE UNIQUE INDEX spaces_owner_external_name ON spaces (owner_id, external_name)
    WHERE external_name IS NOT NULL AND external_name <> '';
CREATE UNIQUE INDEX spaces_galaxy_external_name ON spaces (galaxy_id, external_name)
    WHERE galaxy_id IS NOT NULL AND external_name IS NOT NULL AND external_name <> '';
ALTER TABLE access_rules ADD COLUMN galaxy_bound INTEGER NOT NULL DEFAULT 0;
ALTER TABLE grants ADD COLUMN owner_kind TEXT NOT NULL DEFAULT 'user';
ALTER TABLE grants ADD COLUMN control_revision INTEGER;
ALTER TABLE space_notify ADD COLUMN owner_kind TEXT NOT NULL DEFAULT 'user';
CREATE INDEX space_notify_owner ON space_notify (owner_kind, owner_id);
ALTER TABLE roles ADD COLUMN space_role TEXT;
"#;

const POSTGRES_SCHEMA: &str = r#"
CREATE TABLE galaxies (
    id text COLLATE "C" PRIMARY KEY,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    name text COLLATE "C" NOT NULL UNIQUE,
    title text COLLATE "C" NOT NULL,
    description text COLLATE "C" NOT NULL,
    settings text COLLATE "C" NOT NULL,
    bounds text COLLATE "C" NOT NULL,
    control_revision bigint NOT NULL
);
CREATE TABLE galaxy_members (
    id text COLLATE "C" PRIMARY KEY,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    galaxy_id text COLLATE "C" NOT NULL REFERENCES galaxies (id),
    principal_kind text COLLATE "C" NOT NULL,
    principal_id text COLLATE "C" NOT NULL,
    role text COLLATE "C" NOT NULL,
    direct_owner boolean NOT NULL,
    UNIQUE (galaxy_id, principal_kind, principal_id)
);
CREATE INDEX galaxy_members_principal ON galaxy_members (principal_kind, principal_id);
CREATE TABLE galaxy_volumes (
    id text COLLATE "C" PRIMARY KEY,
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    galaxy_id text COLLATE "C" NOT NULL REFERENCES galaxies (id),
    name text COLLATE "C" NOT NULL,
    kind text COLLATE "C" NOT NULL,
    backend text COLLATE "C",
    quota_bytes bigint NOT NULL,
    method text COLLATE "C" NOT NULL,
    shared_writers boolean NOT NULL,
    state text COLLATE "C" NOT NULL,
    group_id bigint,
    project_id bigint,
    used_bytes bigint,
    unshared_files bigint,
    measured_at bigint,
    delete_after bigint,
    UNIQUE (galaxy_id, name)
);
CREATE INDEX galaxy_volumes_state ON galaxy_volumes (state);
CREATE TABLE volume_mounts (
    volume_id text COLLATE "C" NOT NULL REFERENCES galaxy_volumes (id),
    space_id text COLLATE "C" NOT NULL REFERENCES spaces (id),
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    path text COLLATE "C" NOT NULL,
    read_only boolean NOT NULL,
    PRIMARY KEY (volume_id, space_id),
    UNIQUE (space_id, path)
);
CREATE INDEX volume_mounts_space_id ON volume_mounts (space_id);
CREATE TABLE space_offers (
    space_id text COLLATE "C" PRIMARY KEY REFERENCES spaces (id),
    created_at bigint NOT NULL,
    updated_at bigint NOT NULL,
    revision bigint NOT NULL,
    to_user text COLLATE "C" NOT NULL REFERENCES users (id),
    by_user text COLLATE "C" NOT NULL,
    expires_at bigint NOT NULL
);
CREATE INDEX space_offers_to_user ON space_offers (to_user);
ALTER TABLE spaces ALTER COLUMN owner_id DROP NOT NULL;
ALTER TABLE spaces ADD COLUMN galaxy_id text COLLATE "C" REFERENCES galaxies (id);
ALTER TABLE spaces ADD CONSTRAINT spaces_one_owner
    CHECK ((owner_id IS NULL) <> (galaxy_id IS NULL));
CREATE INDEX spaces_galaxy_id ON spaces (galaxy_id);
CREATE UNIQUE INDEX spaces_galaxy_external_name ON spaces (galaxy_id, external_name)
    WHERE galaxy_id IS NOT NULL AND external_name IS NOT NULL AND external_name <> '';
ALTER TABLE access_rules ADD COLUMN galaxy_bound boolean NOT NULL DEFAULT false;
ALTER TABLE grants ADD COLUMN owner_kind text COLLATE "C" NOT NULL DEFAULT 'user';
ALTER TABLE grants ADD COLUMN control_revision bigint;
ALTER TABLE space_notify ADD COLUMN owner_kind text COLLATE "C" NOT NULL DEFAULT 'user';
CREATE INDEX space_notify_owner ON space_notify (owner_kind, owner_id);
ALTER TABLE roles ADD COLUMN space_role text COLLATE "C";
"#;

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

/// Makes the schema of galaxies when it is not there, and records the
/// migration `schema_version + 1` with the serial of this release plus one.
/// It may be called again.
///
/// On SQLite the statements that this handle's connections keep are
/// forgotten: the store itself changes its schema only before it opens
/// them.
pub async fn add_newer_schema(store: &HubStore) -> StoreResult<()> {
    let number = HubStore::schema_version() + 1;
    let serial = i64::from(openseat_types::release::SERIAL) + 1;
    match store.pinned() {
        HubStore::Sqlite(s) => {
            use sqlx::Connection;
            let mut conn = s.writer_pool().acquire().await.map_err(failed)?;
            let there: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'galaxies'",
            )
            .fetch_one(&mut *conn)
            .await
            .map_err(failed)?;
            if there > 0 {
                return Ok(());
            }
            // As the migrations do: `spaces` is made again under the rows
            // that refer to it.
            sqlx::query("PRAGMA foreign_keys = OFF")
                .execute(&mut *conn)
                .await
                .map_err(failed)?;
            let made: Result<(), sqlx::Error> = async {
                let mut tx = conn.begin().await?;
                sqlx::raw_sql(SQLITE_SCHEMA).execute(&mut *tx).await?;
                sqlx::query(
                    "INSERT INTO schema_migrations (number, applied_at, release_serial)
                     VALUES (?, 0, ?)",
                )
                .bind(number)
                .bind(serial)
                .execute(&mut *tx)
                .await?;
                tx.commit().await
            }
            .await;
            sqlx::query("PRAGMA foreign_keys = ON")
                .execute(&mut *conn)
                .await
                .map_err(failed)?;
            drop(conn);
            made.map_err(failed)?;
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
            let there: bool = sqlx::query_scalar("SELECT to_regclass('galaxies') IS NOT NULL")
                .fetch_one(s.pool_for_tests())
                .await
                .map_err(failed)?;
            if there {
                return Ok(());
            }
            let mut conn = s.pool_for_tests().acquire().await.map_err(failed)?;
            let mut tx = conn
                .begin_with(crate::postgres::tx::BEGIN_WRITING)
                .await
                .map_err(failed)?;
            sqlx::raw_sql(POSTGRES_SCHEMA)
                .execute(&mut *tx)
                .await
                .map_err(failed)?;
            sqlx::query(
                "INSERT INTO schema_migrations (number, applied_at, release_serial)
                 VALUES ($1, 0, $2)",
            )
            .bind(number)
            .bind(serial)
            .execute(&mut *tx)
            .await
            .map_err(failed)?;
            tx.commit().await.map_err(failed)
        }
        HubStore::Following(_) => Err(PINNED),
    }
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

/// Makes the space the galaxy's: `owner_id` null and `galaxy_id` set, as
/// raw SQL. The space reads as `Owner::Galaxy(galaxy)`.
pub async fn give_to_galaxy(store: &HubStore, space: SpaceId, galaxy: GalaxyId) -> StoreResult<()> {
    write_owners(store, space, None, Some(galaxy)).await
}

/// Writes both columns of a space's owner, as raw SQL, also where the
/// newer schema's own rule refuses the row. With both or neither the space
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
