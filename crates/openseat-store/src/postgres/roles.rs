//! `roles` and `access_revision`, and the server role of a group
//! (migration 39).

use super::accounts::{replace_members, texts, token_from};
use super::tx::{End, Tx, TxResult};
use super::{PgStore, get, parsed, sql};
use crate::model::{
    DeletedRole, GroupWrite, GroupWritten, MAX_ROLES_PER_KIND, Millis, RolePerms, RoleRow, RoleUse,
    Token, Written, note_unknown_role_kind, parse_role_kind, refuse_role_shape,
    role_entry_patterns, role_kind_text,
};
use crate::repo::{RoleRepo, StoreError, StoreResult};
use openseat_types::id::GroupId;
use openseat_types::permissions::RoleKind;
use sqlx::postgres::PgRow;

/// The scope of the advisory guard of the writes of roles (kind K): the
/// set of roles, which no row owns. Every write of a role, and the giving
/// of a server role to a group, takes it first, so that a limit and a
/// reference are checked by one writer at a time. The row of
/// `access_revision` is locked last, by the statement that moves it, so
/// that no two writes wait on each other in a cycle.
pub(crate) const ROLES: (&str, &str) = ("roles", "");

/// The members of galaxies that hold a galaxy role. A row whose account or
/// group is gone is nobody.
const MEMBERS_WITH_ROLE: &str = "SELECT COUNT(*) AS n FROM galaxy_members m
     LEFT JOIN users u ON m.principal_kind = 'user' AND u.id = m.principal_id
     LEFT JOIN groups g ON m.principal_kind = 'group' AND g.id = m.principal_id
     WHERE m.role = $1 AND (u.id IS NOT NULL OR g.id IS NOT NULL)";

/// The statement that moves the access revision by one.
const BUMP: &str = "UPDATE access_revision SET value = value + 1 WHERE id = 1 RETURNING value AS n";

/// A role as stored. A row of a kind this release does not know is noted
/// and read as none.
fn role_from(row: &PgRow) -> StoreResult<Option<RoleRow>> {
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
        created_at: get::<Millis, _>(row, "created_at")?,
        updated_at: get::<Millis, _>(row, "updated_at")?,
    }))
}

impl RoleRepo for PgStore {
    async fn list_roles(&self) -> StoreResult<Vec<RoleRow>> {
        let rows = self
            .fetch_list(sql("SELECT * FROM roles ORDER BY kind, name"), role_from)
            .await?;
        Ok(rows.into_iter().flatten().collect())
    }

    async fn role(&self, kind: RoleKind, key: &str) -> StoreResult<Option<RoleRow>> {
        let row = self
            .fetch_opt(
                sql("SELECT * FROM roles WHERE kind = $1 AND key = $2")
                    .bind(role_kind_text(kind))
                    .bind(key),
                role_from,
            )
            .await?;
        Ok(row.flatten())
    }

    async fn role_by_name(&self, kind: RoleKind, name: &str) -> StoreResult<Option<RoleRow>> {
        let row = self
            .fetch_opt(
                sql("SELECT * FROM roles WHERE kind = $1 AND name = $2")
                    .bind(role_kind_text(kind))
                    .bind(name),
                role_from,
            )
            .await?;
        Ok(row.flatten())
    }

    async fn role_use(&self, kind: RoleKind, key: &str) -> StoreResult<RoleUse> {
        let mut used = RoleUse::default();
        match kind {
            RoleKind::Server => {
                used.users = self
                    .count(sql("SELECT COUNT(*) AS n FROM users WHERE role = $1").bind(key))
                    .await?;
                used.groups = self
                    .count(sql("SELECT COUNT(*) AS n FROM groups WHERE server_role = $1").bind(key))
                    .await?;
            }
            RoleKind::Space => {
                used.rules = self
                    .count(sql("SELECT COUNT(*) AS n FROM access_rules WHERE role = $1").bind(key))
                    .await?;
                used.spaces = self
                    .count(
                        sql("SELECT COUNT(DISTINCT space_id) AS n FROM access_rules
                             WHERE role = $1")
                        .bind(key),
                    )
                    .await?;
                used.named_by = self
                    .fetch_list(
                        sql(
                            "SELECT kind, key FROM roles WHERE reach = $1 OR every_space = $1
                               OR space_role = $1
                             ORDER BY kind, key",
                        )
                        .bind(key),
                        |row| {
                            let kind: String = get(row, "kind")?;
                            Ok((parse_role_kind(&kind), get::<String, _>(row, "key")?))
                        },
                    )
                    .await?
                    .into_iter()
                    .filter_map(|(kind, key)| kind.map(|k| (k, key)))
                    .collect();
            }
            RoleKind::Galaxy => {
                used.members = self.count(sql(MEMBERS_WITH_ROLE).bind(key)).await?;
                used.galaxies = self
                    .count(
                        sql(
                            "SELECT COUNT(DISTINCT m.galaxy_id) AS n FROM galaxy_members m
                             LEFT JOIN users u
                               ON m.principal_kind = 'user' AND u.id = m.principal_id
                             LEFT JOIN groups g
                               ON m.principal_kind = 'group' AND g.id = m.principal_id
                             WHERE m.role = $1 AND (u.id IS NOT NULL OR g.id IS NOT NULL)",
                        )
                        .bind(key),
                    )
                    .await?;
            }
        }
        Ok(used)
    }

    async fn group_server_roles(&self) -> StoreResult<Vec<(GroupId, String)>> {
        self.fetch_list(
            sql("SELECT id, server_role FROM groups WHERE server_role IS NOT NULL ORDER BY id"),
            |row| Ok((parsed(row, "id")?, get(row, "server_role")?)),
        )
        .await
    }

    async fn access_revision(&self) -> StoreResult<i64> {
        self.fetch_opt(
            sql("SELECT value FROM access_revision WHERE id = 1"),
            |row| get::<i64, _>(row, "value"),
        )
        .await?
        .ok_or(StoreError::NotFound)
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
        with_retry!(self, "insert_role", |tx| {
            tx.guard_keys(&[ROLES]).await?;
            let held = tx
                .one(
                    sql("SELECT COUNT(*) AS n FROM roles WHERE kind = $1").bind(kind),
                    number,
                )
                .await?;
            if usize::try_from(held).unwrap_or(usize::MAX) >= MAX_ROLES_PER_KIND {
                return Err(StoreError::TooMany.into());
            }
            let same_key = tx
                .one(
                    sql("SELECT COUNT(*) AS n FROM roles WHERE kind = $1 AND key = $2")
                        .bind(kind)
                        .bind(&role.key),
                    number,
                )
                .await?;
            if same_key > 0 {
                return Err(StoreError::Conflict.into());
            }
            if name_is_taken(tx, kind, &role.name, None).await? {
                return Err(StoreError::NameTaken.into());
            }
            check_references(tx, role).await?;
            tx.execute(
                sql(
                    "INSERT INTO roles (kind, key, name, description, permissions, reach,
                        every_space, space_role, locked, seeded, revision, created_at,
                        updated_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, false, false, 1, $9, $10)",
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
                .bind(role.updated_at),
            )
            .await?;
            let access_revision = tx.one(sql(BUMP), number).await?;
            Ok(End::Commit(Written {
                revision: 1,
                access_revision,
            }))
        })
    }

    async fn update_role(&self, role: &RoleRow) -> StoreResult<Written> {
        let kind = role_kind_text(role.kind);
        with_retry!(self, "update_role", |tx| {
            tx.guard_keys(&[ROLES]).await?;
            let stored = stored_role(tx, kind, &role.key)
                .await?
                .ok_or(StoreError::NotFound)?;
            if stored.revision != role.revision {
                return Err(StoreError::Conflict.into());
            }
            if stored.locked {
                return Err(StoreError::Invalid("a locked role is not changed").into());
            }
            if stored.seeded && stored.name != role.name {
                return Err(StoreError::Invalid("a seeded role keeps its name").into());
            }
            if stored.locked != role.locked || stored.seeded != role.seeded {
                return Err(
                    StoreError::Invalid("a role is not locked or seeded by a change").into(),
                );
            }
            refuse_role_shape(role)?;
            if name_is_taken(tx, kind, &role.name, Some(&role.key)).await? {
                return Err(StoreError::NameTaken.into());
            }
            check_references(tx, role).await?;
            let raw = tx
                .one(
                    sql("SELECT permissions AS p FROM roles WHERE kind = $1 AND key = $2")
                        .bind(kind)
                        .bind(&role.key),
                    |row| get::<String, _>(row, "p"),
                )
                .await?;
            let stored = role.permissions.to_stored_keeping(&raw);
            tx.execute(
                sql(
                    "UPDATE roles SET name = $1, description = $2, permissions = $3, reach = $4,
                        every_space = $5, space_role = $6, revision = revision + 1,
                        updated_at = $7
                     WHERE kind = $8 AND key = $9",
                )
                .bind(&role.name)
                .bind(&role.description)
                .bind(&stored)
                .bind(&role.reach)
                .bind(&role.every_space)
                .bind(&role.space_role)
                .bind(role.updated_at)
                .bind(kind)
                .bind(&role.key),
            )
            .await?;
            match role.kind {
                RoleKind::Galaxy => {
                    super::galaxies::raise_where_held(tx, &role.key, role.updated_at).await?;
                }
                RoleKind::Space if stored != raw => {
                    super::galaxies::raise_where_given(tx, &role.key, role.updated_at).await?;
                }
                _ => {}
            }
            let access_revision = tx.one(sql(BUMP), number).await?;
            Ok(End::Commit(Written {
                revision: role.revision + 1,
                access_revision,
            }))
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
        with_retry!(self, "delete_role", |tx| {
            tx.guard_keys(&[ROLES]).await?;
            let Some(stored) = stored_role(tx, text, key).await? else {
                // Already gone: nothing moves.
                let access_revision = tx
                    .one(
                        sql("SELECT value AS n FROM access_revision WHERE id = 1"),
                        number,
                    )
                    .await?;
                return Ok(End::Rollback(DeletedRole {
                    access_revision,
                    revoked: Vec::new(),
                }));
            };
            if stored.revision != revision {
                return Err(StoreError::Conflict.into());
            }
            if stored.seeded || stored.locked {
                return Err(StoreError::Invalid("a seeded role is not deleted").into());
            }
            if kind == RoleKind::Space {
                let named = tx
                    .one(
                        // `space_role` is what a galaxy role gives on its
                        // spaces.
                        sql(
                            "SELECT COUNT(*) AS n FROM roles WHERE reach = $1 OR every_space = $1
                               OR space_role = $1",
                        )
                        .bind(key),
                        number,
                    )
                    .await?;
                if named > 0 {
                    return Err(StoreError::InUse.into());
                }
            }
            if let Some(replacement) = replace_with
                && (replacement == key || stored_role(tx, text, replacement).await?.is_none())
            {
                return Err(StoreError::NotFound.into());
            }
            let held = match kind {
                RoleKind::Server => {
                    tx.one(
                        sql("SELECT COUNT(*) AS n FROM users WHERE role = $1").bind(key),
                        number,
                    )
                    .await?
                        + tx.one(
                            sql("SELECT COUNT(*) AS n FROM groups WHERE server_role = $1")
                                .bind(key),
                            number,
                        )
                        .await?
                }
                RoleKind::Space => {
                    tx.one(
                        sql("SELECT COUNT(*) AS n FROM access_rules WHERE role = $1").bind(key),
                        number,
                    )
                    .await?
                }
                RoleKind::Galaxy => tx.one(sql(MEMBERS_WITH_ROLE).bind(key), number).await?,
            };
            match replace_with {
                None if held > 0 => return Err(StoreError::InUse.into()),
                None => {}
                Some(replacement) => match kind {
                    RoleKind::Server => {
                        tx.execute(
                            sql("UPDATE users SET role = $1, revision = revision + 1,
                                    updated_at = $2 WHERE role = $3")
                            .bind(replacement)
                            .bind(now)
                            .bind(key),
                        )
                        .await?;
                        tx.execute(
                            sql(
                                "UPDATE groups SET server_role = $1, revision = revision + 1,
                                    updated_at = $2 WHERE server_role = $3",
                            )
                            .bind(replacement)
                            .bind(now)
                            .bind(key),
                        )
                        .await?;
                    }
                    // A role belongs to the whole Hub, so the rules of a
                    // galaxy's spaces take the replacement too. A rule that
                    // is bound to its galaxy stays bound.
                    RoleKind::Space => {
                        tx.execute(
                            sql("UPDATE access_rules SET role = $1 WHERE role = $2")
                                .bind(replacement)
                                .bind(key),
                        )
                        .await?;
                    }
                    RoleKind::Galaxy => {
                        super::galaxies::raise_where_held(tx, key, now).await?;
                        // A user with the role `owner` is a direct owner.
                        tx.execute(
                            sql(
                                "UPDATE galaxy_members SET role = $1, revision = revision + 1,
                                    updated_at = $2,
                                    direct_owner = (principal_kind = 'user' AND $1 = 'owner')
                                 WHERE role = $3",
                            )
                            .bind(replacement)
                            .bind(now)
                            .bind(key),
                        )
                        .await?;
                    }
                },
            }
            let (whole, up_to_space) = role_entry_patterns(kind, key);
            let mut revoked = tx
                .all(
                    sql(
                        "DELETE FROM tokens WHERE strpos(scopes, $1) > 0 OR strpos(scopes, $2) > 0
                         RETURNING *",
                    )
                    .bind(&whole)
                    .bind(&up_to_space),
                    token_from,
                )
                .await?;
            revoked.retain(|token| token.expires_at > now);
            revoked.sort_by_key(|token| token.id);
            tx.execute(
                sql("DELETE FROM roles WHERE kind = $1 AND key = $2")
                    .bind(text)
                    .bind(key),
            )
            .await?;
            let access_revision = tx.one(sql(BUMP), number).await?;
            Ok(End::Commit(DeletedRole {
                access_revision,
                revoked,
            }))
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
        let mut tokens = self
            .fetch_list(
                sql(
                    "SELECT * FROM tokens WHERE (strpos(scopes, $1) > 0 OR strpos(scopes, $2) > 0)
                       AND expires_at > $3 ORDER BY id",
                )
                .bind(&whole)
                .bind(&up_to_space)
                .bind(now),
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
        with_retry!(self, "set_group_server_role", |tx| {
            tx.guard_keys(&[ROLES]).await?;
            let stored = tx
                .optional(
                    sql("SELECT revision AS n FROM groups WHERE id = $1 FOR NO KEY UPDATE")
                        .bind(&id),
                    number,
                )
                .await?;
            match stored {
                None => return Err(StoreError::NotFound.into()),
                Some(stored) if stored != group_revision => {
                    return Err(StoreError::Conflict.into());
                }
                Some(_) => {}
            }
            if let Some((key, revision)) = role {
                match stored_role(tx, "server", key).await? {
                    None => return Err(StoreError::NotFound.into()),
                    Some(row) if row.revision != revision => {
                        return Err(StoreError::Conflict.into());
                    }
                    Some(_) => {}
                }
            }
            tx.execute(
                sql(
                    "UPDATE groups SET server_role = $1, updated_at = $2, revision = revision + 1
                     WHERE id = $3",
                )
                .bind(role.map(|(key, _)| key))
                .bind(now)
                .bind(&id),
            )
            .await?;
            let access_revision = tx.one(sql(BUMP), number).await?;
            Ok(End::Commit(Written {
                revision: group_revision + 1,
                access_revision,
            }))
        })
    }

    async fn write_group(&self, write: GroupWrite<'_>) -> StoreResult<GroupWritten> {
        let group = write.group;
        let id = group.id.to_string();
        let members = write.members.map(texts);
        let role_key = write.role.flatten().map(|(key, _)| key);
        with_retry!(self, "write_group", |tx| {
            tx.guard_keys(&[ROLES]).await?;
            if !write.create {
                // Locked before the members are replaced: the guard of
                // `set_group_members`.
                let stored = tx
                    .optional(
                        sql("SELECT revision AS n FROM groups WHERE id = $1 FOR NO KEY UPDATE")
                            .bind(&id),
                        number,
                    )
                    .await?;
                match stored {
                    None => return Err(StoreError::NotFound.into()),
                    Some(stored) if stored != group.revision => {
                        return Err(StoreError::Conflict.into());
                    }
                    Some(_) => {}
                }
            }
            if let Some(Some((key, revision))) = write.role {
                match stored_role(tx, "server", key).await? {
                    None => return Err(StoreError::NotFound.into()),
                    Some(row) if row.revision != revision => {
                        return Err(StoreError::Conflict.into());
                    }
                    Some(_) => {}
                }
            }
            let revision = if write.create {
                tx.execute(
                    sql("INSERT INTO groups
                             (id, created_at, updated_at, revision, name, source, server_role)
                         VALUES ($1, $2, $3, $4, $5, $6, $7)")
                    .bind(&id)
                    .bind(group.created_at)
                    .bind(group.updated_at)
                    .bind(group.revision)
                    .bind(&group.name)
                    .bind(&group.source)
                    .bind(role_key),
                )
                .await?;
                group.revision
            } else {
                tx.execute(
                    sql("UPDATE groups SET updated_at = $1, revision = revision + 1,
                             name = CASE WHEN $2 THEN $3 ELSE name END,
                             source = CASE WHEN $2 THEN $4 ELSE source END,
                             server_role = CASE WHEN $5 THEN $6 ELSE server_role END
                         WHERE id = $7")
                    .bind(group.updated_at)
                    .bind(members.is_some())
                    .bind(&group.name)
                    .bind(&group.source)
                    .bind(write.role.is_some())
                    .bind(role_key)
                    .bind(&id),
                )
                .await?;
                group.revision + 1
            };
            if let Some(members) = &members {
                replace_members(tx, &id, members, group.updated_at).await?;
            }
            // A new group with no role changes nobody's permissions. The
            // row of the access revision is locked last.
            let moves = write.role.is_some() && !(write.create && role_key.is_none());
            let access_revision = if moves {
                Some(tx.one(sql(BUMP), number).await?)
            } else {
                None
            };
            Ok(End::Commit(GroupWritten {
                revision,
                access_revision,
            }))
        })
    }
}

/// The number a statement answers as `n`.
fn number(row: &PgRow) -> StoreResult<i64> {
    get::<i64, _>(row, "n")
}

/// The role as stored, in the transaction. `kind` is its text.
pub(super) async fn stored_role(
    tx: &mut Tx<'_>,
    kind: &str,
    key: &str,
) -> TxResult<Option<RoleRow>> {
    let row = tx
        .optional(
            sql("SELECT * FROM roles WHERE kind = $1 AND key = $2")
                .bind(kind.to_owned())
                .bind(key.to_owned()),
            role_from,
        )
        .await?;
    Ok(row.flatten())
}

/// Whether another role of the kind has the name.
async fn name_is_taken(
    tx: &mut Tx<'_>,
    kind: &str,
    name: &str,
    except: Option<&str>,
) -> TxResult<bool> {
    let taken = tx
        .one(
            sql(
                "SELECT COUNT(*) AS n FROM roles WHERE kind = $1 AND name = $2
                   AND ($3::text IS NULL OR key <> $3)",
            )
            .bind(kind.to_owned())
            .bind(name.to_owned())
            .bind(except.map(str::to_owned)),
            number,
        )
        .await?;
    Ok(taken > 0)
}

/// A server role's reach is `*` or the key of a space role that exists. Its
/// every-space role, and the space role that a galaxy role gives, are the
/// key of one.
async fn check_references(tx: &mut Tx<'_>, role: &RoleRow) -> TxResult<()> {
    for (reach, key) in [
        (true, &role.reach),
        (false, &role.every_space),
        (false, &role.space_role),
    ] {
        let Some(key) = key else { continue };
        if reach && key == "*" {
            continue;
        }
        let found = tx
            .one(
                sql("SELECT COUNT(*) AS n FROM roles WHERE kind = 'space' AND key = $1")
                    .bind(key.to_owned()),
                number,
            )
            .await?;
        if found == 0 {
            return Err(StoreError::InUse.into());
        }
    }
    Ok(())
}

impl PgStore {
    async fn count(&self, query: super::Query<'_>) -> StoreResult<u64> {
        let n = self
            .fetch_opt(query, |row| get::<i64, _>(row, "n"))
            .await?
            .unwrap_or(0);
        Ok(u64::try_from(n).unwrap_or(0))
    }
}

/// A key that is a role made by an administrator must be a row of `roles` of
/// its kind, or nothing is written (`NotFound`). Read under the shared
/// guard of [`ROLES`], so that no delete of the role comes between this and
/// the write.
pub(crate) async fn require_custom_role(
    tx: &mut super::tx::Tx<'_>,
    kind: &str,
    keys: &[String],
) -> super::tx::TxResult<()> {
    for key in keys {
        let held = tx
            .one(
                sql("SELECT COUNT(*) AS n FROM roles WHERE kind = $1 AND key = $2")
                    .bind(kind)
                    .bind(key),
                number,
            )
            .await?;
        if held == 0 {
            return Err(StoreError::NotFound.into());
        }
    }
    Ok(())
}
