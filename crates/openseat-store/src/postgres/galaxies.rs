//! `galaxies` and `galaxy_members` (migration 40).
//!
//! The order of the locks, for every write that takes more than one: the
//! guard of the roles (`roles::ROLES`), the row of the account or the
//! group, the rows of the galaxies in the order of their ids, and what is
//! left to each write after them. `GALAXIES` is taken by `insert_galaxy`
//! before the row of the account, and by the writes of a name after the row
//! that is their guard; the two never wait on each other in a cycle, since
//! `insert_galaxy` holds the account's row in a way that goes with theirs.
//!
//! A row whose account or group is gone is nobody: every statement that
//! answers or counts members or owners asks for the principal too. `MEMBER`
//! does not. It reads the one row that a write is about: the write of a
//! member holds the principal first, and a removal takes such a row away.

use super::roles::{ROLES, stored_role};
use super::spaces::principal_columns;
use super::tx::{End, Tx, TxResult};
use super::{PgStore, corrupt, get, json, parsed, repeated_insert, sql, unmatched};
use crate::model::{Galaxy, GalaxyMember, Millis, Principal, refuse_first_owner};
use crate::repo::{GalaxyRepo, StoreError, StoreResult};
use openseat_types::api::galaxies::GalaxyCounts;
use openseat_types::galaxies::{GalaxyName, MAX_GALAXY_MEMBERS, reserved_prefix};
use openseat_types::id::{GalaxyId, GroupId, UserId};
use sqlx::postgres::PgRow;

/// The scope of the advisory guard of `insert_galaxy` (kind K): the set of
/// the galaxies' names, and with it every name of a space and every alias
/// that holds `--` (GX-77). A write of such a name takes it shared, so that
/// a galaxy and a space never take one prefix at once.
pub(crate) const GALAXIES: (&str, &str) = ("galaxies", "");
/// The guard of a decision over a galaxy's members (kind O).
pub(crate) const LOCK_GALAXY: &str = "SELECT id FROM galaxies WHERE id = $1 FOR NO KEY UPDATE";
/// The guard of `delete_galaxy` (kind P): `FOR UPDATE` also holds back
/// every new row that would refer to it.
pub(crate) const LOCK_GALAXY_TO_DELETE: &str = "SELECT id FROM galaxies WHERE id = $1 FOR UPDATE";
/// The account or the group made a member: it stays until this commits.
const HOLD_USER: &str = "SELECT id FROM users WHERE id = $1 FOR KEY SHARE";
const HOLD_GROUP: &str = "SELECT id FROM groups WHERE id = $1 FOR KEY SHARE";
/// The galaxies a principal is a member of, in the order of their ids.
const LOCK_GALAXIES_OF_PRINCIPAL: &str = "SELECT id FROM galaxies
     WHERE id IN (SELECT galaxy_id FROM galaxy_members
                  WHERE principal_kind = $1 AND principal_id = $2)
     ORDER BY id FOR NO KEY UPDATE";
/// The galaxies where a role is held, in the order of their ids.
const LOCK_GALAXIES_OF_ROLE: &str = "SELECT id FROM galaxies
     WHERE id IN (SELECT galaxy_id FROM galaxy_members WHERE role = $1)
     ORDER BY id FOR NO KEY UPDATE";

const GALAXY: &str = "SELECT * FROM galaxies WHERE id = $1";
const MEMBER: &str = "SELECT * FROM galaxy_members
     WHERE galaxy_id = $1 AND principal_kind = $2 AND principal_id = $3";
/// Who controls the galaxy changed (GX-62).
const RAISE_CONTROL: &str =
    "UPDATE galaxies SET control_revision = control_revision + 1, updated_at = $1 WHERE id = $2";
const INSERT_MEMBER: &str = "INSERT INTO galaxy_members (id, created_at, updated_at, revision,
        galaxy_id, principal_kind, principal_id, role, direct_owner)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)";

fn galaxy_from(row: &PgRow) -> StoreResult<Galaxy> {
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

fn member_from(row: &PgRow) -> StoreResult<GalaxyMember> {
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
            _ => return Err(corrupt("principal_kind")),
        },
        role: get(row, "role")?,
        direct_owner: get(row, "direct_owner")?,
    })
}

fn named_from(row: &PgRow) -> StoreResult<(GalaxyId, GalaxyName)> {
    Ok((parsed(row, "id")?, parsed(row, "name")?))
}

fn number(row: &PgRow) -> StoreResult<i64> {
    get(row, "n")
}

impl GalaxyRepo for PgStore {
    async fn insert_galaxy(
        &self,
        galaxy: &Galaxy,
        owner: &GalaxyMember,
        max: u32,
    ) -> StoreResult<()> {
        refuse_first_owner(galaxy, owner)?;
        let id = galaxy.id.to_string();
        with_retry!(self, "insert_galaxy", |tx| {
            tx.guard_keys(&[GALAXIES]).await?;
            if let Some(stored) = tx.optional(sql(GALAXY).bind(&id), galaxy_from).await? {
                return Ok(End::Rollback(repeated_insert(Some(stored), galaxy)));
            }
            let held = tx
                .one(sql("SELECT COUNT(*) AS n FROM galaxies"), number)
                .await?;
            if held >= i64::from(max) {
                return Err(StoreError::TooMany.into());
            }
            // A custom domain is no label under the Hub's own domain.
            let taken = tx
                .one(
                    sql(
                        "SELECT (SELECT COUNT(*) FROM spaces WHERE starts_with(name, $1))
                          + (SELECT COUNT(*) FROM addresses
                             WHERE kind = 'alias' AND starts_with(value, $1)) AS n",
                    )
                    .bind(reserved_prefix(&galaxy.name)),
                    number,
                )
                .await?;
            if taken > 0 {
                return Err(StoreError::AddressTaken.into());
            }
            if !hold_principal(tx, owner.principal).await? {
                return Err(StoreError::NotFound.into());
            }
            tx.execute(
                sql(
                    "INSERT INTO galaxies (id, created_at, updated_at, revision, name, title,
                        description, settings, bounds, control_revision)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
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
            )
            .await?;
            tx.execute(insert_member(owner, galaxy.control_revision))
                .await?;
            Ok(End::Commit(Ok(())))
        })?
    }

    async fn galaxy(&self, id: GalaxyId) -> StoreResult<Option<Galaxy>> {
        self.fetch_opt(sql(GALAXY).bind(id.to_string()), galaxy_from)
            .await
    }

    async fn galaxy_by_name(&self, name: &str) -> StoreResult<Option<Galaxy>> {
        self.fetch_opt(
            sql("SELECT * FROM galaxies WHERE name = $1").bind(name),
            galaxy_from,
        )
        .await
    }

    async fn list_galaxies(&self) -> StoreResult<Vec<Galaxy>> {
        self.fetch_list(sql("SELECT * FROM galaxies ORDER BY name"), galaxy_from)
            .await
    }

    async fn update_galaxy(&self, galaxy: &Galaxy) -> StoreResult<Galaxy> {
        let id = galaxy.id.to_string();
        with_retry!(self, "update_galaxy", |tx| {
            let stored = tx
                .optional(
                    sql(
                        "UPDATE galaxies SET updated_at = $1, revision = revision + 1, title = $2,
                            description = $3, settings = $4, bounds = $5
                         WHERE id = $6 AND revision = $7
                         RETURNING *",
                    )
                    .bind(galaxy.updated_at)
                    .bind(&galaxy.title)
                    .bind(&galaxy.description)
                    .bind(stored_json(&galaxy.settings))
                    .bind(stored_json(&galaxy.bounds))
                    .bind(&id)
                    .bind(galaxy.revision),
                    galaxy_from,
                )
                .await?;
            match stored {
                Some(stored) => Ok(End::Commit(stored)),
                None => {
                    let stored = tx.optional(sql(GALAXY).bind(&id), galaxy_from).await?;
                    Err(unmatched(stored).into())
                }
            }
        })
    }

    async fn delete_galaxy(&self, id: GalaxyId, revision: i64) -> StoreResult<()> {
        let id = id.to_string();
        with_retry!(self, "delete_galaxy", |tx| {
            tx.guard_row(sql(LOCK_GALAXY_TO_DELETE).bind(&id)).await?;
            match tx.optional(sql(GALAXY).bind(&id), galaxy_from).await? {
                None => return Ok(End::Rollback(())),
                Some(stored) if stored.revision != revision => {
                    return Err(StoreError::Conflict.into());
                }
                Some(_) => {}
            }
            for text in [
                "DELETE FROM galaxy_members WHERE galaxy_id = $1",
                // Fails, and undoes the above, while a space or a volume refers
                // to the galaxy.
                "DELETE FROM galaxies WHERE id = $1",
            ] {
                tx.execute(sql(text).bind(&id)).await?;
            }
            Ok(End::Commit(()))
        })
    }

    async fn galaxy_counts(&self, id: GalaxyId) -> StoreResult<GalaxyCounts> {
        let counts = self
            .fetch_opt(
                sql(
                    "SELECT (SELECT COUNT(*) FROM spaces WHERE galaxy_id = $1) AS spaces,
                        COUNT(*) AS volumes,
                        COALESCE(SUM(quota_bytes), 0)::bigint AS quota_used
                     FROM galaxy_volumes WHERE galaxy_id = $1",
                )
                .bind(id.to_string()),
                |row| {
                    let count =
                        |column| Ok(u64::try_from(get::<i64, _>(row, column)?).unwrap_or(0));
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
        self.fetch_list(
            sql("SELECT m.* FROM galaxy_members m
                 LEFT JOIN users u ON m.principal_kind = 'user' AND u.id = m.principal_id
                 LEFT JOIN groups g ON m.principal_kind = 'group' AND g.id = m.principal_id
                 WHERE m.galaxy_id = $1 AND (u.id IS NOT NULL OR g.id IS NOT NULL)
                 ORDER BY m.principal_kind DESC, m.principal_id")
            .bind(id.to_string()),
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
        let (kind, principal) = principal_columns(member.principal);
        let direct_owner = member.principal.owns_directly(&member.role);
        with_retry!(self, "put_galaxy_member", |tx| {
            // The guard of the roles before the galaxy's: a write of a role
            // holds it alone and then locks the galaxies where it is held.
            tx.guard_keys_shared(&[ROLES]).await?;
            if !hold_principal(tx, member.principal).await? {
                return Err(StoreError::NotFound.into());
            }
            tx.lock_ids(sql(LOCK_GALAXY).bind(&id)).await?;
            let galaxy = tx
                .optional(sql(GALAXY).bind(&id), galaxy_from)
                .await?
                .ok_or(StoreError::NotFound)?;
            match stored_role(tx, "galaxy", &member.role).await? {
                None => return Err(StoreError::NotFound.into()),
                Some(role) if role.revision != role_revision => {
                    return Err(StoreError::Conflict.into());
                }
                Some(_) => {}
            }
            let before = tx
                .optional(
                    sql(MEMBER).bind(&id).bind(kind).bind(&principal),
                    member_from,
                )
                .await?;
            if before.as_ref().map_or(0, |row| row.revision) != expected {
                return Err(StoreError::Conflict.into());
            }
            let after = match before {
                Some(before) if before.role == member.role => {
                    return Ok(End::Rollback(before));
                }
                Some(before) => {
                    if !direct_owner {
                        refuse_last_owner(tx, &id, &before).await?;
                    }
                    tx.execute(
                        sql("UPDATE galaxy_members SET role = $1, direct_owner = $2,
                                updated_at = $3, revision = revision + 1
                             WHERE id = $4")
                        .bind(&member.role)
                        .bind(direct_owner)
                        .bind(member.updated_at)
                        .bind(before.id.to_string()),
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
                    let held = tx
                        .one(
                            sql("SELECT COUNT(*) AS n FROM galaxy_members m
                                 LEFT JOIN users u
                                   ON m.principal_kind = 'user' AND u.id = m.principal_id
                                 LEFT JOIN groups g
                                   ON m.principal_kind = 'group' AND g.id = m.principal_id
                                 WHERE m.galaxy_id = $1
                                   AND (u.id IS NOT NULL OR g.id IS NOT NULL)")
                            .bind(&id),
                            number,
                        )
                        .await?;
                    if held >= i64::from(MAX_GALAXY_MEMBERS) {
                        return Err(StoreError::TooMany.into());
                    }
                    // It begins above every revision that a member of the galaxy
                    // ever had, one that was removed too: each write of a member
                    // raises both by one.
                    let revision = galaxy.control_revision + 1;
                    tx.execute(insert_member(member, revision)).await?;
                    GalaxyMember {
                        direct_owner,
                        revision,
                        ..member.clone()
                    }
                }
            };
            tx.execute(sql(RAISE_CONTROL).bind(member.updated_at).bind(&id))
                .await?;
            Ok(End::Commit(after))
        })
    }

    async fn delete_galaxy_member(
        &self,
        galaxy: GalaxyId,
        principal: Principal,
        expected: i64,
        now: Millis,
    ) -> StoreResult<bool> {
        let id = galaxy.to_string();
        let (kind, principal) = principal_columns(principal);
        with_retry!(self, "delete_galaxy_member", |tx| {
            tx.guard_row(sql(LOCK_GALAXY).bind(&id)).await?;
            let Some(member) = tx
                .optional(
                    sql(MEMBER).bind(&id).bind(kind).bind(&principal),
                    member_from,
                )
                .await?
            else {
                return Ok(End::Rollback(false));
            };
            if member.revision != expected {
                return Err(StoreError::Conflict.into());
            }
            refuse_last_owner(tx, &id, &member).await?;
            tx.execute(sql("DELETE FROM galaxy_members WHERE id = $1").bind(member.id.to_string()))
                .await?;
            tx.execute(sql(RAISE_CONTROL).bind(now).bind(&id)).await?;
            Ok(End::Commit(true))
        })
    }

    async fn galaxy_roles_of_user(&self, user: UserId) -> StoreResult<Vec<(GalaxyId, String)>> {
        self.fetch_list(
            sql("SELECT DISTINCT m.galaxy_id, m.role FROM galaxy_members m
                 JOIN users u ON u.id = $1
                 WHERE (m.principal_kind = 'user' AND m.principal_id = u.id)
                    OR (m.principal_kind = 'group' AND m.principal_id IN
                        (SELECT group_id FROM group_members WHERE user_id = u.id))
                 ORDER BY m.galaxy_id, m.role")
            .bind(user.to_string()),
            |row| Ok((parsed(row, "galaxy_id")?, get(row, "role")?)),
        )
        .await
    }

    async fn galaxy_roles_of_group(&self, group: GroupId) -> StoreResult<Vec<(GalaxyId, String)>> {
        self.fetch_list(
            sql("SELECT m.galaxy_id, m.role FROM galaxy_members m
                 JOIN groups g ON g.id = m.principal_id
                 WHERE m.principal_kind = 'group' AND m.principal_id = $1
                 ORDER BY m.galaxy_id")
            .bind(group.to_string()),
            |row| Ok((parsed(row, "galaxy_id")?, get(row, "role")?)),
        )
        .await
    }

    async fn ownerless_galaxies(&self) -> StoreResult<Vec<(GalaxyId, GalaxyName)>> {
        self.fetch_list(
            sql("SELECT g.id, g.name FROM galaxies g
                 WHERE NOT EXISTS (SELECT 1 FROM galaxy_members m
                     JOIN users u ON u.id = m.principal_id
                     WHERE m.galaxy_id = g.id AND m.principal_kind = 'user'
                       AND m.direct_owner AND NOT u.disabled)
                 ORDER BY g.name"),
            named_from,
        )
        .await
    }
}

/// What a galaxy's row holds as JSON.
fn stored_json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("a galaxy's values serialise to JSON")
}

/// The new row of a member. The store says who is a direct owner.
fn insert_member(member: &GalaxyMember, revision: i64) -> super::Query<'static> {
    let (kind, principal) = principal_columns(member.principal);
    sql(INSERT_MEMBER)
        .bind(member.id.to_string())
        .bind(member.created_at)
        .bind(member.updated_at)
        .bind(revision)
        .bind(member.galaxy_id.to_string())
        .bind(kind)
        .bind(principal)
        .bind(member.role.clone())
        .bind(member.principal.owns_directly(&member.role))
}

/// Holds the account or the group in place until the transaction ends, and
/// answers whether it is there: its delete locks the row to delete it, and
/// then removes the rows of its memberships.
async fn hold_principal(tx: &mut Tx<'_>, principal: Principal) -> TxResult<bool> {
    let (hold, read, id) = match principal {
        Principal::User(id) => (
            HOLD_USER,
            "SELECT COUNT(*) AS n FROM users WHERE id = $1",
            id.to_string(),
        ),
        Principal::Group(id) => (
            HOLD_GROUP,
            "SELECT COUNT(*) AS n FROM groups WHERE id = $1",
            id.to_string(),
        ),
    };
    tx.lock_ids(sql(hold).bind(id.clone())).await?;
    Ok(tx.one(sql(read).bind(id), number).await? > 0)
}

/// Refuses to take `owner` from the last enabled account that holds it
/// directly in the galaxy, whose row is locked.
async fn refuse_last_owner(tx: &mut Tx<'_>, galaxy: &str, member: &GalaxyMember) -> TxResult<()> {
    if !member.direct_owner {
        return Ok(());
    }
    let (_, principal) = principal_columns(member.principal);
    let last = tx
        .one(
            sql(
                "SELECT COUNT(*) AS n FROM users u WHERE u.id = $2 AND NOT u.disabled
                   AND NOT EXISTS (SELECT 1 FROM galaxy_members m
                       JOIN users o ON o.id = m.principal_id
                       WHERE m.galaxy_id = $1 AND m.principal_kind = 'user'
                         AND m.direct_owner AND NOT o.disabled AND o.id <> u.id)",
            )
            .bind(galaxy.to_owned())
            .bind(principal),
            number,
        )
        .await?;
    if last > 0 {
        return Err(StoreError::LastOwner.into());
    }
    Ok(())
}

/// Locks the galaxies of an account or a group whose own row is locked:
/// before anything of it is removed when it is deleted, and when an account
/// is disabled. A decision over the owners of one of them (`refuse_last_owner`)
/// has committed then, or it waits and sees what this transaction wrote.
pub(super) async fn lock_galaxies_of(
    tx: &mut Tx<'_>,
    kind: &'static str,
    id: &str,
) -> TxResult<()> {
    tx.lock_ids(
        sql(LOCK_GALAXIES_OF_PRINCIPAL)
            .bind(kind)
            .bind(id.to_owned()),
    )
    .await?;
    Ok(())
}

/// The account or the group leaves its galaxies: their control revisions
/// move. Answers those that have no enabled direct owner now and had this
/// one, by name.
pub(super) async fn leave_galaxies(
    tx: &mut Tx<'_>,
    kind: &'static str,
    id: &str,
) -> TxResult<Vec<(GalaxyId, GalaxyName)>> {
    let lost = tx
        .all(
            sql("SELECT g.id, g.name FROM galaxies g
                 JOIN galaxy_members m ON m.galaxy_id = g.id
                 JOIN users u ON u.id = m.principal_id
                 WHERE m.principal_kind = 'user' AND $1 = 'user' AND m.principal_id = $2
                   AND m.direct_owner AND NOT u.disabled
                   AND NOT EXISTS (SELECT 1 FROM galaxy_members n
                       JOIN users o ON o.id = n.principal_id
                       WHERE n.galaxy_id = g.id AND n.principal_kind = 'user'
                         AND n.direct_owner AND NOT o.disabled AND o.id <> u.id)
                 ORDER BY g.name")
            .bind(kind)
            .bind(id.to_owned()),
            named_from,
        )
        .await?;
    for text in [
        "UPDATE galaxies SET control_revision = control_revision + 1
         WHERE id IN (SELECT galaxy_id FROM galaxy_members
                      WHERE principal_kind = $1 AND principal_id = $2)",
        "DELETE FROM galaxy_members WHERE principal_kind = $1 AND principal_id = $2",
    ] {
        tx.execute(sql(text).bind(kind).bind(id.to_owned())).await?;
    }
    Ok(lost)
}

/// A galaxy role changes: the control revision of every galaxy where it is
/// held moves (GX-62). The guard of the roles is held alone.
pub(super) async fn raise_where_held(tx: &mut Tx<'_>, role: &str, now: Millis) -> TxResult<()> {
    tx.lock_ids(sql(LOCK_GALAXIES_OF_ROLE).bind(role.to_owned()))
        .await?;
    tx.execute(
        sql(
            "UPDATE galaxies SET control_revision = control_revision + 1, updated_at = $1
             WHERE id IN (SELECT galaxy_id FROM galaxy_members WHERE role = $2)",
        )
        .bind(now)
        .bind(role.to_owned()),
    )
    .await?;
    Ok(())
}

/// Refuses a space's name or an alias that begins with a galaxy's name and
/// `--` (GX-77). Under the shared guard of [`GALAXIES`], so that no galaxy
/// of that name is made before this commits.
pub(super) async fn refuse_reserved(tx: &mut Tx<'_>, name: &str) -> TxResult<()> {
    // No galaxy's name holds `--`, so only what stands before the first one
    // can be one.
    let Some((galaxy, _)) = name.split_once("--") else {
        return Ok(());
    };
    tx.lock_keys_shared(&[GALAXIES]).await?;
    let held = tx
        .one(
            sql("SELECT COUNT(*) AS n FROM galaxies WHERE name = $1").bind(galaxy.to_owned()),
            number,
        )
        .await?;
    if held > 0 {
        return Err(StoreError::AddressTaken.into());
    }
    Ok(())
}
