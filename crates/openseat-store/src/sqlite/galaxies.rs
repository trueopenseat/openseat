//! `galaxies` and `galaxy_members` (migration 40).
//!
//! Every write runs in one transaction of the one writer, so what it reads
//! is what it decides on. A row whose account or group is gone is nobody:
//! every statement that answers or counts members or owners asks for the
//! principal too. `MEMBER` does not. It reads the one row that a write is
//! about: the write of a member asks for the principal first, and a removal
//! takes such a row away.

use super::roles::{scalar, stored_role};
use super::spaces::principal_columns;
use super::{
    SqliteStore, corrupt, execute, fetch_list, fetch_opt, get, json, map_error, parsed,
    repeated_insert, unmatched,
};
use crate::model::{Galaxy, GalaxyMember, Millis, Principal, refuse_first_owner};
use crate::repo::{GalaxyRepo, StoreError, StoreResult};
use openseat_types::api::galaxies::GalaxyCounts;
use openseat_types::galaxies::{GalaxyName, MAX_GALAXY_MEMBERS, reserved_prefix};
use openseat_types::id::{GalaxyId, GroupId, UserId};
use openseat_types::permissions::RoleKind;
use sqlx::SqliteConnection;
use sqlx::sqlite::SqliteRow;

const GALAXY: &str = "SELECT * FROM galaxies WHERE id = ?";
const MEMBER: &str = "SELECT * FROM galaxy_members
     WHERE galaxy_id = ? AND principal_kind = ? AND principal_id = ?";
/// Who controls the galaxy changed (GX-62).
const RAISE_CONTROL: &str =
    "UPDATE galaxies SET control_revision = control_revision + 1, updated_at = ? WHERE id = ?";

fn galaxy_from(row: &SqliteRow) -> StoreResult<Galaxy> {
    Ok(Galaxy {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        name: parsed(row, "name")?,
        title: get(row, "title")?,
        description: get(row, "description")?,
        settings: json(row, "settings")?,
        bounds: json(row, "bounds")?,
        control_revision: get(row, "control_revision")?,
    })
}

fn member_from(row: &SqliteRow) -> StoreResult<GalaxyMember> {
    let kind: String = get(row, "principal_kind")?;
    Ok(GalaxyMember {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        galaxy_id: parsed(row, "galaxy_id")?,
        principal: match kind.as_str() {
            "user" => Principal::User(parsed(row, "principal_id")?),
            "group" => Principal::Group(parsed(row, "principal_id")?),
            other => return Err(corrupt("principal_kind", other)),
        },
        role: get(row, "role")?,
        direct_owner: get(row, "direct_owner")?,
    })
}

fn named_from(row: &SqliteRow) -> StoreResult<(GalaxyId, GalaxyName)> {
    Ok((parsed(row, "id")?, parsed(row, "name")?))
}

impl GalaxyRepo for SqliteStore {
    async fn insert_galaxy(
        &self,
        galaxy: &Galaxy,
        owner: &GalaxyMember,
        max: u32,
    ) -> StoreResult<()> {
        refuse_first_owner(galaxy, owner)?;
        let id = galaxy.id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let stored = fetch_opt(sqlx::query(GALAXY).bind(&id), &mut *tx, galaxy_from).await?;
        if stored.is_some() {
            return repeated_insert(stored, galaxy);
        }
        let held = scalar(&mut tx, sqlx::query("SELECT COUNT(*) AS n FROM galaxies")).await?;
        if held >= i64::from(max) {
            return Err(StoreError::TooMany);
        }
        // A custom domain is no label under the Hub's own domain.
        let taken = scalar(
            &mut tx,
            sqlx::query(
                "SELECT (SELECT COUNT(*) FROM spaces WHERE substr(name, 1, length(?1)) = ?1)
                  + (SELECT COUNT(*) FROM addresses
                     WHERE kind = 'alias' AND substr(value, 1, length(?1)) = ?1) AS n",
            )
            .bind(reserved_prefix(&galaxy.name)),
        )
        .await?;
        if taken > 0 {
            return Err(StoreError::AddressTaken);
        }
        if !principal_exists(&mut tx, owner.principal).await? {
            return Err(StoreError::NotFound);
        }
        execute(
            sqlx::query(
                "INSERT INTO galaxies (id, created_at, updated_at, revision, name, title,
                    description, settings, bounds, control_revision)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&id)
            .bind(galaxy.created_at)
            .bind(galaxy.updated_at)
            .bind(galaxy.revision)
            .bind(galaxy.name.as_str())
            .bind(&galaxy.title)
            .bind(&galaxy.description)
            .bind(stored_json(&galaxy.settings))
            .bind(stored_json(&galaxy.bounds))
            .bind(galaxy.control_revision),
            &mut *tx,
        )
        .await?;
        insert_member(&mut tx, owner, galaxy.control_revision).await?;
        tx.commit().await.map_err(map_error)
    }

    async fn galaxy(&self, id: GalaxyId) -> StoreResult<Option<Galaxy>> {
        fetch_opt(
            sqlx::query(GALAXY).bind(id.to_string()),
            &self.readers,
            galaxy_from,
        )
        .await
    }

    async fn galaxy_by_name(&self, name: &str) -> StoreResult<Option<Galaxy>> {
        fetch_opt(
            sqlx::query("SELECT * FROM galaxies WHERE name = ?").bind(name),
            &self.readers,
            galaxy_from,
        )
        .await
    }

    async fn list_galaxies(&self) -> StoreResult<Vec<Galaxy>> {
        fetch_list(
            sqlx::query("SELECT * FROM galaxies ORDER BY name"),
            &self.readers,
            galaxy_from,
        )
        .await
    }

    async fn update_galaxy(&self, galaxy: &Galaxy) -> StoreResult<Galaxy> {
        let id = galaxy.id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let changed = execute(
            sqlx::query(
                "UPDATE galaxies SET updated_at = ?, revision = revision + 1, title = ?,
                    description = ?, settings = ?, bounds = ?
                 WHERE id = ? AND revision = ?",
            )
            .bind(galaxy.updated_at)
            .bind(&galaxy.title)
            .bind(&galaxy.description)
            .bind(stored_json(&galaxy.settings))
            .bind(stored_json(&galaxy.bounds))
            .bind(&id)
            .bind(galaxy.revision),
            &mut *tx,
        )
        .await?;
        let stored = fetch_opt(sqlx::query(GALAXY).bind(&id), &mut *tx, galaxy_from).await?;
        match stored {
            Some(stored) if changed > 0 => {
                tx.commit().await.map_err(map_error)?;
                Ok(stored)
            }
            stored => Err(unmatched(stored)),
        }
    }

    async fn delete_galaxy(&self, id: GalaxyId, revision: i64) -> StoreResult<()> {
        let id = id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        match fetch_opt(sqlx::query(GALAXY).bind(&id), &mut *tx, galaxy_from).await? {
            None => return Ok(()),
            Some(stored) if stored.revision != revision => return Err(StoreError::Conflict),
            Some(_) => {}
        }
        for sql in [
            "DELETE FROM galaxy_members WHERE galaxy_id = ?",
            // Fails, and undoes the above, while a space or a volume refers
            // to the galaxy.
            "DELETE FROM galaxies WHERE id = ?",
        ] {
            execute(sqlx::query(sql).bind(&id), &mut *tx).await?;
        }
        tx.commit().await.map_err(map_error)
    }

    async fn galaxy_counts(&self, id: GalaxyId) -> StoreResult<GalaxyCounts> {
        let counts = fetch_opt(
            sqlx::query(
                "SELECT (SELECT COUNT(*) FROM spaces WHERE galaxy_id = ?1) AS spaces,
                    COUNT(*) AS volumes, COALESCE(SUM(quota_bytes), 0) AS quota_used
                 FROM galaxy_volumes WHERE galaxy_id = ?1",
            )
            .bind(id.to_string()),
            &self.readers,
            |row| {
                let count = |column| Ok(u64::try_from(get::<i64>(row, column)?).unwrap_or(0));
                Ok(GalaxyCounts {
                    spaces: count("spaces")?,
                    volumes: count("volumes")?,
                    quota_used: count("quota_used")?,
                })
            },
        )
        .await?;
        Ok(counts.unwrap_or_default())
    }

    async fn galaxy_members(&self, id: GalaxyId) -> StoreResult<Vec<GalaxyMember>> {
        fetch_list(
            sqlx::query(
                "SELECT m.* FROM galaxy_members m
                 LEFT JOIN users u ON m.principal_kind = 'user' AND u.id = m.principal_id
                 LEFT JOIN groups g ON m.principal_kind = 'group' AND g.id = m.principal_id
                 WHERE m.galaxy_id = ? AND (u.id IS NOT NULL OR g.id IS NOT NULL)
                 ORDER BY m.principal_kind DESC, m.principal_id",
            )
            .bind(id.to_string()),
            &self.readers,
            member_from,
        )
        .await
    }

    async fn put_galaxy_member(
        &self,
        member: &GalaxyMember,
        expected: i64,
        role_revision: i64,
    ) -> StoreResult<GalaxyMember> {
        let id = member.galaxy_id.to_string();
        let direct_owner = member.principal.owns_directly(&member.role);
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if !principal_exists(&mut tx, member.principal).await? {
            return Err(StoreError::NotFound);
        }
        let galaxy = fetch_opt(sqlx::query(GALAXY).bind(&id), &mut *tx, galaxy_from)
            .await?
            .ok_or(StoreError::NotFound)?;
        match stored_role(&mut tx, RoleKind::Galaxy, &member.role).await? {
            None => return Err(StoreError::NotFound),
            Some(role) if role.revision != role_revision => return Err(StoreError::Conflict),
            Some(_) => {}
        }
        let before = stored_member(&mut tx, &id, member.principal).await?;
        if before.as_ref().map_or(0, |row| row.revision) != expected {
            return Err(StoreError::Conflict);
        }
        let after = match before {
            Some(before) if before.role == member.role => return Ok(before),
            Some(before) => {
                if !direct_owner {
                    refuse_last_owner(&mut tx, &id, &before).await?;
                }
                execute(
                    sqlx::query(
                        "UPDATE galaxy_members SET role = ?, direct_owner = ?, updated_at = ?,
                            revision = revision + 1 WHERE id = ?",
                    )
                    .bind(&member.role)
                    .bind(direct_owner)
                    .bind(member.updated_at)
                    .bind(before.id.to_string()),
                    &mut *tx,
                )
                .await?;
                GalaxyMember {
                    role: member.role.clone(),
                    direct_owner,
                    updated_at: member.updated_at,
                    revision: before.revision + 1,
                    ..before
                }
            }
            None => {
                let held = scalar(
                    &mut tx,
                    sqlx::query(
                        "SELECT COUNT(*) AS n FROM galaxy_members m
                         LEFT JOIN users u ON m.principal_kind = 'user' AND u.id = m.principal_id
                         LEFT JOIN groups g
                           ON m.principal_kind = 'group' AND g.id = m.principal_id
                         WHERE m.galaxy_id = ? AND (u.id IS NOT NULL OR g.id IS NOT NULL)",
                    )
                    .bind(&id),
                )
                .await?;
                if held >= i64::from(MAX_GALAXY_MEMBERS) {
                    return Err(StoreError::TooMany);
                }
                // It begins above every revision that a member of the galaxy
                // ever had, one that was removed too: each write of a member
                // raises both by one.
                let revision = galaxy.control_revision + 1;
                insert_member(&mut tx, member, revision).await?;
                GalaxyMember {
                    direct_owner,
                    revision,
                    ..member.clone()
                }
            }
        };
        execute(
            sqlx::query(RAISE_CONTROL).bind(member.updated_at).bind(&id),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(after)
    }

    async fn delete_galaxy_member(
        &self,
        galaxy: GalaxyId,
        principal: Principal,
        expected: i64,
        now: Millis,
    ) -> StoreResult<bool> {
        let id = galaxy.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let Some(member) = stored_member(&mut tx, &id, principal).await? else {
            return Ok(false);
        };
        if member.revision != expected {
            return Err(StoreError::Conflict);
        }
        refuse_last_owner(&mut tx, &id, &member).await?;
        execute(
            sqlx::query("DELETE FROM galaxy_members WHERE id = ?").bind(member.id.to_string()),
            &mut *tx,
        )
        .await?;
        execute(sqlx::query(RAISE_CONTROL).bind(now).bind(&id), &mut *tx).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(true)
    }

    async fn galaxy_roles_of_user(&self, user: UserId) -> StoreResult<Vec<(GalaxyId, String)>> {
        fetch_list(
            sqlx::query(
                "SELECT DISTINCT m.galaxy_id, m.role FROM galaxy_members m
                 JOIN users u ON u.id = ?
                 WHERE (m.principal_kind = 'user' AND m.principal_id = u.id)
                    OR (m.principal_kind = 'group' AND m.principal_id IN
                        (SELECT group_id FROM group_members WHERE user_id = u.id))
                 ORDER BY m.galaxy_id, m.role",
            )
            .bind(user.to_string()),
            &self.readers,
            |row| Ok((parsed(row, "galaxy_id")?, get(row, "role")?)),
        )
        .await
    }

    async fn galaxy_roles_of_group(&self, group: GroupId) -> StoreResult<Vec<(GalaxyId, String)>> {
        fetch_list(
            sqlx::query(
                "SELECT m.galaxy_id, m.role FROM galaxy_members m
                 JOIN groups g ON g.id = m.principal_id
                 WHERE m.principal_kind = 'group' AND m.principal_id = ?
                 ORDER BY m.galaxy_id",
            )
            .bind(group.to_string()),
            &self.readers,
            |row| Ok((parsed(row, "galaxy_id")?, get(row, "role")?)),
        )
        .await
    }

    async fn ownerless_galaxies(&self) -> StoreResult<Vec<(GalaxyId, GalaxyName)>> {
        fetch_list(
            sqlx::query(
                "SELECT g.id, g.name FROM galaxies g
                 WHERE NOT EXISTS (SELECT 1 FROM galaxy_members m
                     JOIN users u ON u.id = m.principal_id
                     WHERE m.galaxy_id = g.id AND m.principal_kind = 'user'
                       AND m.direct_owner = 1 AND u.disabled = 0)
                 ORDER BY g.name",
            ),
            &self.readers,
            named_from,
        )
        .await
    }
}

/// What a galaxy's row holds as JSON.
fn stored_json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("a galaxy's values serialise to JSON")
}

/// Stores the new row of a member. The store says who is a direct owner.
async fn insert_member(
    conn: &mut SqliteConnection,
    member: &GalaxyMember,
    revision: i64,
) -> StoreResult<u64> {
    let (kind, principal) = principal_columns(member.principal);
    execute(
        sqlx::query(
            "INSERT INTO galaxy_members (id, created_at, updated_at, revision, galaxy_id,
                principal_kind, principal_id, role, direct_owner)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(member.id.to_string())
        .bind(member.created_at)
        .bind(member.updated_at)
        .bind(revision)
        .bind(member.galaxy_id.to_string())
        .bind(kind)
        .bind(principal)
        .bind(&member.role)
        .bind(member.principal.owns_directly(&member.role)),
        &mut *conn,
    )
    .await
}

async fn stored_member(
    conn: &mut SqliteConnection,
    galaxy: &str,
    principal: Principal,
) -> StoreResult<Option<GalaxyMember>> {
    let (kind, principal) = principal_columns(principal);
    fetch_opt(
        sqlx::query(MEMBER).bind(galaxy).bind(kind).bind(principal),
        &mut *conn,
        member_from,
    )
    .await
}

async fn principal_exists(conn: &mut SqliteConnection, principal: Principal) -> StoreResult<bool> {
    let (sql, id) = match principal {
        Principal::User(id) => (
            "SELECT COUNT(*) AS n FROM users WHERE id = ?",
            id.to_string(),
        ),
        Principal::Group(id) => (
            "SELECT COUNT(*) AS n FROM groups WHERE id = ?",
            id.to_string(),
        ),
    };
    Ok(scalar(conn, sqlx::query(sql).bind(id)).await? > 0)
}

/// Refuses to take `owner` from the last enabled account that holds it
/// directly in the galaxy.
async fn refuse_last_owner(
    conn: &mut SqliteConnection,
    galaxy: &str,
    member: &GalaxyMember,
) -> StoreResult<()> {
    if !member.direct_owner {
        return Ok(());
    }
    let (_, principal) = principal_columns(member.principal);
    let last = scalar(
        conn,
        sqlx::query(
            "SELECT COUNT(*) AS n FROM users u WHERE u.id = ?2 AND u.disabled = 0
               AND NOT EXISTS (SELECT 1 FROM galaxy_members m
                   JOIN users o ON o.id = m.principal_id
                   WHERE m.galaxy_id = ?1 AND m.principal_kind = 'user'
                     AND m.direct_owner = 1 AND o.disabled = 0 AND o.id <> u.id)",
        )
        .bind(galaxy)
        .bind(principal),
    )
    .await?;
    if last > 0 {
        return Err(StoreError::LastOwner);
    }
    Ok(())
}

/// The account or the group leaves its galaxies: their control revisions
/// move. Answers those that have no enabled direct owner now and had this
/// one, by name. The row of the principal is still there.
pub(super) async fn leave_galaxies(
    conn: &mut SqliteConnection,
    kind: &'static str,
    id: &str,
) -> StoreResult<Vec<(GalaxyId, GalaxyName)>> {
    let lost = fetch_list(
        sqlx::query(
            "SELECT g.id, g.name FROM galaxies g
             JOIN galaxy_members m ON m.galaxy_id = g.id
             JOIN users u ON u.id = m.principal_id
             WHERE m.principal_kind = 'user' AND ?1 = 'user' AND m.principal_id = ?2
               AND m.direct_owner = 1 AND u.disabled = 0
               AND NOT EXISTS (SELECT 1 FROM galaxy_members n
                   JOIN users o ON o.id = n.principal_id
                   WHERE n.galaxy_id = g.id AND n.principal_kind = 'user'
                     AND n.direct_owner = 1 AND o.disabled = 0 AND o.id <> u.id)
             ORDER BY g.name",
        )
        .bind(kind)
        .bind(id),
        &mut *conn,
        named_from,
    )
    .await?;
    for sql in [
        "UPDATE galaxies SET control_revision = control_revision + 1
         WHERE id IN (SELECT galaxy_id FROM galaxy_members
                      WHERE principal_kind = ? AND principal_id = ?)",
        "DELETE FROM galaxy_members WHERE principal_kind = ? AND principal_id = ?",
    ] {
        execute(sqlx::query(sql).bind(kind).bind(id), &mut *conn).await?;
    }
    Ok(lost)
}

/// A galaxy role changes: the control revision of every galaxy where it is
/// held moves (GX-62).
pub(super) async fn raise_where_held(
    conn: &mut SqliteConnection,
    role: &str,
    now: Millis,
) -> StoreResult<()> {
    execute(
        sqlx::query(
            "UPDATE galaxies SET control_revision = control_revision + 1, updated_at = ?
             WHERE id IN (SELECT galaxy_id FROM galaxy_members WHERE role = ?)",
        )
        .bind(now)
        .bind(role),
        &mut *conn,
    )
    .await?;
    Ok(())
}

/// Refuses a space's name or an alias that begins with a galaxy's name and
/// `--` (GX-77).
pub(super) async fn refuse_reserved(conn: &mut SqliteConnection, name: &str) -> StoreResult<()> {
    // No galaxy's name holds `--`, so only what stands before the first one
    // can be one.
    let Some((galaxy, _)) = name.split_once("--") else {
        return Ok(());
    };
    let held = scalar(
        conn,
        sqlx::query("SELECT COUNT(*) AS n FROM galaxies WHERE name = ?").bind(galaxy),
    )
    .await?;
    if held > 0 {
        return Err(StoreError::AddressTaken);
    }
    Ok(())
}
