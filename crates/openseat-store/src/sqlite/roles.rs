//! `roles` and `access_revision`, and the server role of a group
//! (migration 39).

use super::accounts::token_from;
use super::{SqliteStore, fetch_list, fetch_opt, get, map_error, parsed};
use crate::model::{
    DeletedRole, GroupWrite, GroupWritten, MAX_ROLES_PER_KIND, Millis, RolePerms, RoleRow, RoleUse,
    Token, Written, note_unknown_role_kind, parse_role_kind, refuse_role_shape,
    role_entry_patterns, role_kind_text,
};
use crate::repo::{RoleRepo, StoreError, StoreResult};
use openseat_types::id::GroupId;
use openseat_types::permissions::RoleKind;
use sqlx::SqliteConnection;
use sqlx::sqlite::SqliteRow;

/// The members of galaxies that hold a galaxy role. A row whose account or
/// group is gone is nobody.
const MEMBERS_WITH_ROLE: &str = "SELECT COUNT(*) AS n FROM galaxy_members m
     LEFT JOIN users u ON m.principal_kind = 'user' AND u.id = m.principal_id
     LEFT JOIN groups g ON m.principal_kind = 'group' AND g.id = m.principal_id
     WHERE m.role = ? AND (u.id IS NOT NULL OR g.id IS NOT NULL)";

/// A role as stored. A row of a kind this release does not know is noted
/// and read as none.
fn role_from(row: &SqliteRow) -> StoreResult<Option<RoleRow>> {
    let kind: String = get(row, "kind")?;
    let Some(kind) = parse_role_kind(&kind) else {
        note_unknown_role_kind(&kind);
        return Ok(None);
    };
    let permissions: String = get(row, "permissions")?;
    Ok(Some(RoleRow {
        kind,
        key: get(row, "key")?,
        name: get(row, "name")?,
        description: get(row, "description")?,
        permissions: RolePerms::from_stored(&permissions, kind),
        reach: get(row, "reach")?,
        every_space: get(row, "every_space")?,
        space_role: get(row, "space_role")?,
        locked: get(row, "locked")?,
        seeded: get(row, "seeded")?,
        revision: get(row, "revision")?,
        created_at: get::<Millis>(row, "created_at")?,
        updated_at: get::<Millis>(row, "updated_at")?,
    }))
}

impl RoleRepo for SqliteStore {
    async fn list_roles(&self) -> StoreResult<Vec<RoleRow>> {
        let rows = fetch_list(
            sqlx::query("SELECT * FROM roles ORDER BY kind, name"),
            &self.readers,
            role_from,
        )
        .await?;
        Ok(rows.into_iter().flatten().collect())
    }

    async fn role(&self, kind: RoleKind, key: &str) -> StoreResult<Option<RoleRow>> {
        let row = fetch_opt(
            sqlx::query("SELECT * FROM roles WHERE kind = ? AND key = ?")
                .bind(role_kind_text(kind))
                .bind(key),
            &self.readers,
            role_from,
        )
        .await?;
        Ok(row.flatten())
    }

    async fn role_by_name(&self, kind: RoleKind, name: &str) -> StoreResult<Option<RoleRow>> {
        let row = fetch_opt(
            sqlx::query("SELECT * FROM roles WHERE kind = ? AND name = ?")
                .bind(role_kind_text(kind))
                .bind(name),
            &self.readers,
            role_from,
        )
        .await?;
        Ok(row.flatten())
    }

    async fn role_use(&self, kind: RoleKind, key: &str) -> StoreResult<RoleUse> {
        let mut used = RoleUse::default();
        match kind {
            RoleKind::Server => {
                used.users =
                    count(self, "SELECT COUNT(*) AS n FROM users WHERE role = ?", key).await?;
                used.groups = count(
                    self,
                    "SELECT COUNT(*) AS n FROM groups WHERE server_role = ?",
                    key,
                )
                .await?;
            }
            RoleKind::Space => {
                used.rules = count(
                    self,
                    "SELECT COUNT(*) AS n FROM access_rules WHERE role = ?",
                    key,
                )
                .await?;
                used.spaces = count(
                    self,
                    "SELECT COUNT(DISTINCT space_id) AS n FROM access_rules WHERE role = ?",
                    key,
                )
                .await?;
                used.named_by = fetch_list(
                    sqlx::query(
                        "SELECT kind, key FROM roles
                         WHERE reach = ?1 OR every_space = ?1 OR space_role = ?1
                         ORDER BY kind, key",
                    )
                    .bind(key),
                    &self.readers,
                    |row| {
                        let kind: String = get(row, "kind")?;
                        Ok((parse_role_kind(&kind), get::<String>(row, "key")?))
                    },
                )
                .await?
                .into_iter()
                .filter_map(|(kind, key)| kind.map(|k| (k, key)))
                .collect();
            }
            RoleKind::Galaxy => {
                used.members = count(self, MEMBERS_WITH_ROLE, key).await?;
                used.galaxies = count(
                    self,
                    "SELECT COUNT(DISTINCT m.galaxy_id) AS n FROM galaxy_members m
                     LEFT JOIN users u ON m.principal_kind = 'user' AND u.id = m.principal_id
                     LEFT JOIN groups g ON m.principal_kind = 'group' AND g.id = m.principal_id
                     WHERE m.role = ? AND (u.id IS NOT NULL OR g.id IS NOT NULL)",
                    key,
                )
                .await?;
            }
        }
        Ok(used)
    }

    async fn group_server_roles(&self) -> StoreResult<Vec<(GroupId, String)>> {
        fetch_list(
            sqlx::query(
                "SELECT id, server_role FROM groups WHERE server_role IS NOT NULL ORDER BY id",
            ),
            &self.readers,
            |row| Ok((parsed(row, "id")?, get(row, "server_role")?)),
        )
        .await
    }

    async fn access_revision(&self) -> StoreResult<i64> {
        let value = fetch_opt(
            sqlx::query("SELECT value FROM access_revision WHERE id = 1"),
            &self.readers,
            |row| get::<i64>(row, "value"),
        )
        .await?;
        value.ok_or(StoreError::NotFound)
    }

    async fn insert_role(&self, role: &RoleRow) -> StoreResult<Written> {
        if role.locked || role.seeded {
            return Err(StoreError::Invalid("only the migration seeds a role"));
        }
        refuse_role_shape(role)?;
        if role.key.parse::<openseat_types::id::RoleId>().is_err() {
            return Err(StoreError::Invalid("a new role's key is a UUID"));
        }
        let kind = role_kind_text(role.kind);
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let held = scalar(
            &mut tx,
            sqlx::query("SELECT COUNT(*) AS n FROM roles WHERE kind = ?").bind(kind),
        )
        .await?;
        if usize::try_from(held).unwrap_or(usize::MAX) >= MAX_ROLES_PER_KIND {
            return Err(StoreError::TooMany);
        }
        if scalar(
            &mut tx,
            sqlx::query("SELECT COUNT(*) AS n FROM roles WHERE kind = ? AND key = ?")
                .bind(kind)
                .bind(&role.key),
        )
        .await?
            > 0
        {
            return Err(StoreError::Conflict);
        }
        if name_is_taken(&mut tx, kind, &role.name, None).await? {
            return Err(StoreError::NameTaken);
        }
        check_references(&mut tx, role).await?;
        sqlx::query(
            "INSERT INTO roles (kind, key, name, description, permissions, reach, every_space,
                space_role, locked, seeded, revision, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, 0, 1, ?, ?)",
        )
        .bind(kind)
        .bind(&role.key)
        .bind(&role.name)
        .bind(&role.description)
        .bind(role.permissions.to_stored())
        .bind(&role.reach)
        .bind(&role.every_space)
        .bind(&role.space_role)
        .bind(role.created_at)
        .bind(role.updated_at)
        .execute(&mut *tx)
        .await
        .map_err(map_error)?;
        let access_revision = bump(&mut tx).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(Written {
            revision: 1,
            access_revision,
        })
    }

    async fn update_role(&self, role: &RoleRow) -> StoreResult<Written> {
        let kind = role_kind_text(role.kind);
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let stored = stored_role(&mut tx, role.kind, &role.key)
            .await?
            .ok_or(StoreError::NotFound)?;
        if stored.revision != role.revision {
            return Err(StoreError::Conflict);
        }
        if stored.locked {
            return Err(StoreError::Invalid("a locked role is not changed"));
        }
        if stored.seeded && stored.name != role.name {
            return Err(StoreError::Invalid("a seeded role keeps its name"));
        }
        if stored.locked != role.locked || stored.seeded != role.seeded {
            return Err(StoreError::Invalid(
                "a role is not locked or seeded by a change",
            ));
        }
        refuse_role_shape(role)?;
        if name_is_taken(&mut tx, kind, &role.name, Some(&role.key)).await? {
            return Err(StoreError::NameTaken);
        }
        check_references(&mut tx, role).await?;
        let raw: String =
            sqlx::query_scalar("SELECT permissions FROM roles WHERE kind = ? AND key = ?")
                .bind(kind)
                .bind(&role.key)
                .fetch_one(&mut *tx)
                .await
                .map_err(map_error)?;
        let stored = role.permissions.to_stored_keeping(&raw);
        sqlx::query(
            "UPDATE roles SET name = ?, description = ?, permissions = ?, reach = ?,
                every_space = ?, space_role = ?, revision = revision + 1, updated_at = ?
             WHERE kind = ? AND key = ?",
        )
        .bind(&role.name)
        .bind(&role.description)
        .bind(&stored)
        .bind(&role.reach)
        .bind(&role.every_space)
        .bind(&role.space_role)
        .bind(role.updated_at)
        .bind(kind)
        .bind(&role.key)
        .execute(&mut *tx)
        .await
        .map_err(map_error)?;
        match role.kind {
            RoleKind::Galaxy => {
                super::galaxies::raise_where_held(&mut tx, &role.key, role.updated_at).await?;
            }
            RoleKind::Space if stored != raw => {
                super::galaxies::raise_where_given(&mut tx, &role.key, role.updated_at).await?;
            }
            _ => {}
        }
        let access_revision = bump(&mut tx).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(Written {
            revision: role.revision + 1,
            access_revision,
        })
    }

    async fn delete_role(
        &self,
        kind: RoleKind,
        key: &str,
        revision: i64,
        replace_with: Option<&str>,
        now: Millis,
    ) -> StoreResult<DeletedRole> {
        let text = role_kind_text(kind);
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let Some(stored) = stored_role(&mut tx, kind, key).await? else {
            // Already gone: nothing moves.
            let access_revision = scalar(
                &mut tx,
                sqlx::query("SELECT value AS n FROM access_revision WHERE id = 1"),
            )
            .await?;
            return Ok(DeletedRole {
                access_revision,
                revoked: Vec::new(),
            });
        };
        if stored.revision != revision {
            return Err(StoreError::Conflict);
        }
        if stored.seeded || stored.locked {
            return Err(StoreError::Invalid("a seeded role is not deleted"));
        }
        if kind == RoleKind::Space
            && scalar(
                &mut tx,
                // `space_role` is what a galaxy role gives on its spaces.
                sqlx::query(
                    "SELECT COUNT(*) AS n FROM roles
                     WHERE reach = ?1 OR every_space = ?1 OR space_role = ?1",
                )
                .bind(key),
            )
            .await?
                > 0
        {
            return Err(StoreError::InUse);
        }
        if let Some(replacement) = replace_with
            && (replacement == key || stored_role(&mut tx, kind, replacement).await?.is_none())
        {
            return Err(StoreError::NotFound);
        }
        let held = match kind {
            RoleKind::Server => {
                scalar(
                    &mut tx,
                    sqlx::query("SELECT COUNT(*) AS n FROM users WHERE role = ?").bind(key),
                )
                .await?
                    + scalar(
                        &mut tx,
                        sqlx::query("SELECT COUNT(*) AS n FROM groups WHERE server_role = ?")
                            .bind(key),
                    )
                    .await?
            }
            RoleKind::Space => {
                scalar(
                    &mut tx,
                    sqlx::query("SELECT COUNT(*) AS n FROM access_rules WHERE role = ?").bind(key),
                )
                .await?
            }
            RoleKind::Galaxy => scalar(&mut tx, sqlx::query(MEMBERS_WITH_ROLE).bind(key)).await?,
        };
        match replace_with {
            None if held > 0 => return Err(StoreError::InUse),
            None => {}
            Some(replacement) => match kind {
                RoleKind::Server => {
                    for statement in [
                        sqlx::query(
                            "UPDATE users SET role = ?, revision = revision + 1, updated_at = ?
                             WHERE role = ?",
                        ),
                        sqlx::query(
                            "UPDATE groups SET server_role = ?, revision = revision + 1,
                                updated_at = ? WHERE server_role = ?",
                        ),
                    ] {
                        statement
                            .bind(replacement)
                            .bind(now)
                            .bind(key)
                            .execute(&mut *tx)
                            .await
                            .map_err(map_error)?;
                    }
                }
                // A role belongs to the whole Hub, so the rules of a
                // galaxy's spaces take the replacement too. A rule that is
                // bound to its galaxy stays bound.
                RoleKind::Space => {
                    sqlx::query("UPDATE access_rules SET role = ? WHERE role = ?")
                        .bind(replacement)
                        .bind(key)
                        .execute(&mut *tx)
                        .await
                        .map_err(map_error)?;
                }
                RoleKind::Galaxy => {
                    super::galaxies::raise_where_held(&mut tx, key, now).await?;
                    // A user with the role `owner` is a direct owner.
                    sqlx::query(
                        "UPDATE galaxy_members SET role = ?1, revision = revision + 1,
                            updated_at = ?2,
                            direct_owner = (principal_kind = 'user' AND ?1 = 'owner')
                         WHERE role = ?3",
                    )
                    .bind(replacement)
                    .bind(now)
                    .bind(key)
                    .execute(&mut *tx)
                    .await
                    .map_err(map_error)?;
                }
            },
        }
        let (whole, up_to_space) = role_entry_patterns(kind, key);
        let mut revoked = fetch_list(
            sqlx::query(
                "SELECT * FROM tokens WHERE instr(scopes, ?1) > 0 OR instr(scopes, ?2) > 0
                 ORDER BY id",
            )
            .bind(&whole)
            .bind(&up_to_space),
            &mut *tx,
            token_from,
        )
        .await?;
        sqlx::query("DELETE FROM tokens WHERE instr(scopes, ?1) > 0 OR instr(scopes, ?2) > 0")
            .bind(&whole)
            .bind(&up_to_space)
            .execute(&mut *tx)
            .await
            .map_err(map_error)?;
        revoked.retain(|token| token.expires_at > now);
        sqlx::query("DELETE FROM roles WHERE kind = ? AND key = ?")
            .bind(text)
            .bind(key)
            .execute(&mut *tx)
            .await
            .map_err(map_error)?;
        let access_revision = bump(&mut tx).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(DeletedRole {
            access_revision,
            revoked,
        })
    }

    async fn tokens_of_role(
        &self,
        kind: RoleKind,
        key: &str,
        now: Millis,
        limit: u32,
    ) -> StoreResult<(Vec<Token>, u64)> {
        let (whole, up_to_space) = role_entry_patterns(kind, key);
        let mut tokens = fetch_list(
            sqlx::query(
                "SELECT * FROM tokens WHERE (instr(scopes, ?1) > 0 OR instr(scopes, ?2) > 0)
                   AND expires_at > ?3 ORDER BY id",
            )
            .bind(&whole)
            .bind(&up_to_space)
            .bind(now),
            &self.readers,
            token_from,
        )
        .await?;
        let count = tokens.len() as u64;
        tokens.truncate(limit as usize);
        Ok((tokens, count))
    }

    async fn set_group_server_role(
        &self,
        group: GroupId,
        group_revision: i64,
        role: Option<(&str, i64)>,
        now: Millis,
    ) -> StoreResult<Written> {
        let id = group.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let stored: Option<i64> = sqlx::query_scalar("SELECT revision FROM groups WHERE id = ?")
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_error)?;
        match stored {
            None => return Err(StoreError::NotFound),
            Some(stored) if stored != group_revision => return Err(StoreError::Conflict),
            Some(_) => {}
        }
        if let Some((key, revision)) = role {
            match stored_role(&mut tx, RoleKind::Server, key).await? {
                None => return Err(StoreError::NotFound),
                Some(row) if row.revision != revision => return Err(StoreError::Conflict),
                Some(_) => {}
            }
        }
        sqlx::query(
            "UPDATE groups SET server_role = ?, updated_at = ?, revision = revision + 1
             WHERE id = ?",
        )
        .bind(role.map(|(key, _)| key))
        .bind(now)
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(map_error)?;
        let access_revision = bump(&mut tx).await?;
        tx.commit().await.map_err(map_error)?;
        Ok(Written {
            revision: group_revision + 1,
            access_revision,
        })
    }

    async fn write_group(&self, write: GroupWrite<'_>) -> StoreResult<GroupWritten> {
        let group = write.group;
        let id = group.id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        if !write.create {
            let stored: Option<i64> =
                sqlx::query_scalar("SELECT revision FROM groups WHERE id = ?")
                    .bind(&id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(map_error)?;
            match stored {
                None => return Err(StoreError::NotFound),
                Some(stored) if stored != group.revision => return Err(StoreError::Conflict),
                Some(_) => {}
            }
        }
        if let Some(Some((key, revision))) = write.role {
            match stored_role(&mut tx, RoleKind::Server, key).await? {
                None => return Err(StoreError::NotFound),
                Some(row) if row.revision != revision => return Err(StoreError::Conflict),
                Some(_) => {}
            }
        }
        let role_key = write.role.flatten().map(|(key, _)| key);
        let revision = if write.create {
            sqlx::query(
                "INSERT INTO groups
                     (id, created_at, updated_at, revision, name, source, server_role)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&id)
            .bind(group.created_at)
            .bind(group.updated_at)
            .bind(group.revision)
            .bind(&group.name)
            .bind(&group.source)
            .bind(role_key)
            .execute(&mut *tx)
            .await
            .map_err(map_error)?;
            group.revision
        } else {
            let details = write.members.is_some();
            sqlx::query(
                "UPDATE groups SET updated_at = ?1, revision = revision + 1,
                     name = CASE WHEN ?2 THEN ?3 ELSE name END,
                     source = CASE WHEN ?2 THEN ?4 ELSE source END,
                     server_role = CASE WHEN ?5 THEN ?6 ELSE server_role END
                 WHERE id = ?7",
            )
            .bind(group.updated_at)
            .bind(details)
            .bind(&group.name)
            .bind(&group.source)
            .bind(write.role.is_some())
            .bind(role_key)
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(map_error)?;
            group.revision + 1
        };
        if let Some(members) = write.members {
            super::accounts::replace_members(&mut tx, &id, members, group.updated_at).await?;
        }
        // A new group with no role changes nobody's permissions.
        let moves = write.role.is_some() && !(write.create && role_key.is_none());
        let access_revision = if moves {
            Some(bump(&mut tx).await?)
        } else {
            None
        };
        tx.commit().await.map_err(map_error)?;
        Ok(GroupWritten {
            revision,
            access_revision,
        })
    }
}

/// One number a query answers as `n`.
pub(super) async fn scalar(
    conn: &mut SqliteConnection,
    query: super::Query<'_>,
) -> StoreResult<i64> {
    let row = query.fetch_one(&mut *conn).await.map_err(map_error)?;
    get::<i64>(&row, "n")
}

/// The role as stored, in the writer's transaction.
pub(super) async fn stored_role(
    conn: &mut SqliteConnection,
    kind: RoleKind,
    key: &str,
) -> StoreResult<Option<RoleRow>> {
    let row = fetch_opt(
        sqlx::query("SELECT * FROM roles WHERE kind = ? AND key = ?")
            .bind(role_kind_text(kind))
            .bind(key),
        &mut *conn,
        role_from,
    )
    .await?;
    Ok(row.flatten())
}

/// Whether another role of the kind has the name.
async fn name_is_taken(
    conn: &mut SqliteConnection,
    kind: &str,
    name: &str,
    except: Option<&str>,
) -> StoreResult<bool> {
    let taken = scalar(
        conn,
        sqlx::query(
            "SELECT COUNT(*) AS n FROM roles WHERE kind = ?1 AND name = ?2
               AND (?3 IS NULL OR key <> ?3)",
        )
        .bind(kind)
        .bind(name)
        .bind(except),
    )
    .await?;
    Ok(taken > 0)
}

/// A server role's reach is `*` or the key of a space role that exists. Its
/// every-space role, and the space role that a galaxy role gives, are the
/// key of one.
async fn check_references(conn: &mut SqliteConnection, role: &RoleRow) -> StoreResult<()> {
    for (reach, key) in [
        (true, &role.reach),
        (false, &role.every_space),
        (false, &role.space_role),
    ] {
        let Some(key) = key else { continue };
        if reach && key == "*" {
            continue;
        }
        let found = scalar(
            conn,
            sqlx::query("SELECT COUNT(*) AS n FROM roles WHERE kind = 'space' AND key = ?")
                .bind(key),
        )
        .await?;
        if found == 0 {
            return Err(StoreError::InUse);
        }
    }
    Ok(())
}

/// Moves the access revision by one, and answers it.
async fn bump(conn: &mut SqliteConnection) -> StoreResult<i64> {
    scalar(
        conn,
        sqlx::query(
            "UPDATE access_revision SET value = value + 1 WHERE id = 1 RETURNING value AS n",
        ),
    )
    .await
}

async fn count(store: &SqliteStore, text: &'static str, key: &str) -> StoreResult<u64> {
    let n = fetch_opt(sqlx::query(text).bind(key), &store.readers, |row| {
        get::<i64>(row, "n")
    })
    .await?
    .unwrap_or(0);
    Ok(u64::try_from(n).unwrap_or(0))
}

/// A key that is a role made by an administrator must be a row of `roles` of
/// its kind, or nothing is written (`NotFound`). Read inside the writer's
/// transaction, so that no delete of the role comes between this and the
/// write.
pub(super) async fn require_custom_role(
    conn: &mut SqliteConnection,
    kind: &str,
    keys: &[String],
) -> StoreResult<()> {
    for key in keys {
        let held = scalar(
            conn,
            sqlx::query("SELECT COUNT(*) AS n FROM roles WHERE kind = ? AND key = ?")
                .bind(kind)
                .bind(key),
        )
        .await?;
        if held == 0 {
            return Err(StoreError::NotFound);
        }
    }
    Ok(())
}
