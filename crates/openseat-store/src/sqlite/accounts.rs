//! `users`, `groups`, `group_members`, `identities`, `tokens` and
//! `login_attempts`.

use super::{
    SqliteStore, execute, fetch_list, fetch_opt, get, json, map_error, parsed, repeated_insert,
    unmatched,
};
use crate::model::{
    AttemptPolicy, DeletedCredentials, Group, Identity, IdentityId, LoginAttempt, LoginReservation,
    Millis, ServerRole, Token, UNKNOWN_NOT_WRITTEN, User, role_kind_text, roles_named,
};
use crate::repo::{GroupRepo, StoreError, StoreResult, TokenRepo, UserRepo};
use openseat_types::galaxies::GalaxyName;
use openseat_types::id::{EventId, GalaxyId, GroupId, TokenId, UserId};
use openseat_types::permissions::RoleKind;
use sqlx::sqlite::SqliteRow;
use std::net::IpAddr;

fn user_from(row: &SqliteRow) -> StoreResult<User> {
    let role: String = get(row, "role")?;
    Ok(User {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        name: get(row, "name")?,
        email: get(row, "email")?,
        role: ServerRole::from_stored(&role),
        password_hash: get(row, "password_hash")?,
        must_change_password: get(row, "must_change_password")?,
        otp_expires_at: get(row, "otp_expires_at")?,
        disabled: get(row, "disabled")?,
        mail_off: get(row, "mail_off")?,
        email_verified: get(row, "email_verified")?,
    })
}

/// The keys of a role an administrator made, to be found in `roles`.
fn custom_keys(role: ServerRole) -> Vec<String> {
    match role {
        ServerRole::Custom(id) => vec![id.to_string()],
        _ => Vec::new(),
    }
}

impl UserRepo for SqliteStore {
    async fn insert_user(&self, user: &User) -> StoreResult<()> {
        let role = user
            .role
            .key()
            .ok_or(StoreError::Invalid(UNKNOWN_NOT_WRITTEN))?
            .into_owned();
        let custom = custom_keys(user.role);
        // The next number is taken in the insert's transaction. A repeated
        // insert uses one up; numbers need not be dense.
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let number: i64 =
            sqlx::query_scalar("UPDATE user_numbers SET last = last + 1 RETURNING last")
                .fetch_one(&mut *tx)
                .await
                .map_err(map_error)?;
        super::roles::require_custom_role(&mut tx, "server", &custom).await?;
        let done = sqlx::query(
            "INSERT INTO users (id, created_at, updated_at, revision, name, email, role,
                password_hash, must_change_password, otp_expires_at, disabled, mail_off,
                email_verified, number)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(user.id.to_string())
        .bind(user.created_at)
        .bind(user.updated_at)
        .bind(user.revision)
        .bind(&user.name)
        .bind(&user.email)
        .bind(&role)
        .bind(&user.password_hash)
        .bind(user.must_change_password)
        .bind(user.otp_expires_at)
        .bind(user.disabled)
        .bind(user.mail_off)
        .bind(user.email_verified)
        .bind(number)
        .execute(&mut *tx)
        .await
        .map_err(map_error)?;
        tx.commit().await.map_err(map_error)?;
        if done.rows_affected() == 0 {
            return repeated_insert(self.user_on(&self.writer, user.id).await?, user);
        }
        Ok(())
    }

    async fn user(&self, id: UserId) -> StoreResult<Option<User>> {
        self.user_on(&self.readers, id).await
    }

    async fn user_by_name(&self, name: &str) -> StoreResult<Option<User>> {
        sqlx::query("SELECT * FROM users WHERE name = ?")
            .bind(name)
            .fetch_optional(&self.readers)
            .await
            .map_err(map_error)?
            .as_ref()
            .map(user_from)
            .transpose()
    }

    async fn list_users(&self) -> StoreResult<Vec<User>> {
        sqlx::query("SELECT * FROM users ORDER BY name")
            .fetch_all(&self.readers)
            .await
            .map_err(map_error)?
            .iter()
            .map(user_from)
            .collect()
    }

    async fn list_users_numbered(&self) -> StoreResult<Vec<(User, Option<i64>)>> {
        sqlx::query("SELECT * FROM users ORDER BY name")
            .fetch_all(&self.readers)
            .await
            .map_err(map_error)?
            .iter()
            .map(|row| Ok((user_from(row)?, get(row, "number")?)))
            .collect()
    }

    async fn update_user(&self, user: &User) -> StoreResult<User> {
        let role = user.role.key().map(std::borrow::Cow::into_owned);
        let custom = custom_keys(user.role);
        let done = sqlx::query(
            "UPDATE users SET updated_at = ?, revision = revision + 1, name = ?, email = ?,
                role = COALESCE(?, role), password_hash = ?, must_change_password = ?, otp_expires_at = ?,
                disabled = ?, mail_off = ?, email_verified = ?
             WHERE id = ? AND revision = ?
               AND (? IS NULL OR EXISTS (SELECT 1 FROM roles WHERE kind = 'server' AND key = ?))",
        )
        .bind(user.updated_at)
        .bind(&user.name)
        .bind(&user.email)
        .bind(&role)
        .bind(&user.password_hash)
        .bind(user.must_change_password)
        .bind(user.otp_expires_at)
        .bind(user.disabled)
        .bind(user.mail_off)
        .bind(user.email_verified)
        .bind(user.id.to_string())
        .bind(user.revision)
        .bind(custom.first())
        .bind(custom.first())
        .execute(&self.writer)
        .await
        .map_err(map_error)?;
        if done.rows_affected() == 0 {
            return Err(match self.user_on(&self.writer, user.id).await? {
                Some(stored) if stored.revision == user.revision => StoreError::NotFound,
                Some(_) => StoreError::Conflict,
                None => StoreError::NotFound,
            });
        }
        Ok(User {
            revision: user.revision + 1,
            ..user.clone()
        })
    }

    async fn update_user_keeping_an_admin(&self, user: &User) -> StoreResult<User> {
        // One statement on the one writer: the count and the write cannot be
        // parted by another change.
        let role = user.role.key().map(std::borrow::Cow::into_owned);
        let custom = custom_keys(user.role);
        let gives_admin = user.role == ServerRole::Admin && !user.disabled;
        let done = sqlx::query(
            "UPDATE users SET updated_at = ?, revision = revision + 1, name = ?, email = ?,
                role = COALESCE(?, role), password_hash = ?, must_change_password = ?, otp_expires_at = ?,
                disabled = ?, mail_off = ?, email_verified = ?
             WHERE id = ? AND revision = ?
               AND (NOT (role = 'admin' AND disabled = 0) OR ?
                    OR EXISTS (SELECT 1 FROM users o WHERE o.id <> users.id
                               AND o.role = 'admin' AND o.disabled = 0))
               AND (? IS NULL OR EXISTS (SELECT 1 FROM roles WHERE kind = 'server' AND key = ?))",
        )
        .bind(user.updated_at)
        .bind(&user.name)
        .bind(&user.email)
        .bind(&role)
        .bind(&user.password_hash)
        .bind(user.must_change_password)
        .bind(user.otp_expires_at)
        .bind(user.disabled)
        .bind(user.mail_off)
        .bind(user.email_verified)
        .bind(user.id.to_string())
        .bind(user.revision)
        .bind(gives_admin)
        .bind(custom.first())
        .bind(custom.first())
        .execute(&self.writer)
        .await
        .map_err(map_error)?;
        if done.rows_affected() == 0 {
            let stored = self.user_on(&self.writer, user.id).await?;
            if let (Some(stored), Some(key)) = (&stored, custom.first())
                && stored.revision == user.revision
            {
                let mut conn = self.writer.acquire().await.map_err(map_error)?;
                if super::roles::require_custom_role(&mut conn, "server", std::slice::from_ref(key))
                    .await
                    .is_err()
                {
                    return Err(StoreError::NotFound);
                }
            }
            return Err(match stored {
                Some(stored) if stored.revision == user.revision => StoreError::InUse,
                Some(_) => StoreError::Conflict,
                None => StoreError::NotFound,
            });
        }
        Ok(User {
            revision: user.revision + 1,
            ..user.clone()
        })
    }

    async fn user_number(&self, id: UserId) -> StoreResult<Option<i64>> {
        let number: Option<Option<i64>> =
            sqlx::query_scalar("SELECT number FROM users WHERE id = ?")
                .bind(id.to_string())
                .fetch_optional(&self.readers)
                .await
                .map_err(map_error)?;
        Ok(number.flatten())
    }

    async fn delete_user(
        &self,
        id: UserId,
        revision: i64,
    ) -> StoreResult<Vec<(GalaxyId, GalaxyName)>> {
        self.delete_user_in(id, revision, false).await
    }

    async fn delete_user_keeping_an_admin(
        &self,
        id: UserId,
        revision: i64,
    ) -> StoreResult<Vec<(GalaxyId, GalaxyName)>> {
        self.delete_user_in(id, revision, true).await
    }
}

impl SqliteStore {
    /// `delete_user`, and `delete_user_keeping_an_admin` where `keep_an_admin`
    /// is set: the count of the other administrators and the delete are one
    /// transaction on the one writer.
    async fn delete_user_in(
        &self,
        id: UserId,
        revision: i64,
        keep_an_admin: bool,
    ) -> StoreResult<Vec<(GalaxyId, GalaxyName)>> {
        let id = id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let stored: Option<i64> = sqlx::query_scalar("SELECT revision FROM users WHERE id = ?")
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_error)?;
        match stored {
            None => return Ok(Vec::new()),
            Some(stored) if stored != revision => return Err(StoreError::Conflict),
            Some(_) => {}
        }
        if keep_an_admin {
            let last: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM users u WHERE u.id = ? AND u.role = 'admin' AND u.disabled = 0
                   AND NOT EXISTS (SELECT 1 FROM users o WHERE o.id <> u.id
                                   AND o.role = 'admin' AND o.disabled = 0)",
            )
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_error)?;
            if last.is_some() {
                return Err(StoreError::LastAdministrator);
            }
        }
        for sql in [
            "DELETE FROM auth_codes
             WHERE session_id IN (SELECT id FROM sessions WHERE user_id = ?)",
            "DELETE FROM content_sessions
             WHERE session_id IN (SELECT id FROM sessions WHERE user_id = ?)",
            "DELETE FROM sessions WHERE user_id = ?",
            "DELETE FROM tokens WHERE user_id = ?",
            // The run hooks of the account go with its tokens (webhooks,
            // C21): a run hook is a token of its creator. A push hook acts
            // as nobody and stays.
            "DELETE FROM space_hooks WHERE created_by = ? AND kind = 'run'",
            "DELETE FROM group_members WHERE user_id = ?",
            "DELETE FROM identities WHERE user_id = ?",
            "DELETE FROM device_codes WHERE user_id = ?",
            "DELETE FROM access_rules WHERE principal_kind = 'user' AND principal_id = ?",
            // The account's connections, and the sources it set: their
            // setter is gone, so nobody stands behind them.
            "DELETE FROM grants WHERE user_id = ?",
            "DELETE FROM connections WHERE user_id = ?",
            "DELETE FROM sources WHERE set_by = ?",
        ] {
            execute(sqlx::query(sql).bind(&id), &mut *tx).await?;
        }
        super::galaxies::end_offers_of(&mut tx, &id).await?;
        let ownerless = super::galaxies::leave_galaxies(&mut tx, "user", &id).await?;
        // Fails, and undoes the above, while a space, deployment, change or
        // run refers to the account.
        execute(
            sqlx::query("DELETE FROM users WHERE id = ?").bind(&id),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(ownerless)
    }
}

fn group_from(row: &SqliteRow) -> StoreResult<Group> {
    Ok(Group {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        name: get(row, "name")?,
        source: get(row, "source")?,
    })
}

pub(super) fn identity_from(row: &SqliteRow) -> StoreResult<Identity> {
    Ok(Identity {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        user_id: parsed(row, "user_id")?,
        provider: get(row, "provider")?,
        subject: get(row, "subject")?,
    })
}

const ADD_MEMBER: &str = "INSERT INTO group_members (id, created_at, group_id, user_id)
     VALUES (?, ?, ?, ?)
     ON CONFLICT (group_id, user_id) DO NOTHING";

/// Makes `users` the members of the group, in the writer's transaction.
/// Members that stay keep their rows: only the others are removed.
pub(super) async fn replace_members(
    conn: &mut sqlx::SqliteConnection,
    group: &str,
    users: &[UserId],
    now: Millis,
) -> StoreResult<()> {
    let wanted = serde_json::to_string(&users).expect("ids serialise to JSON");
    execute(
        sqlx::query(
            "DELETE FROM group_members
             WHERE group_id = ? AND user_id NOT IN (SELECT value FROM json_each(?))",
        )
        .bind(group)
        .bind(wanted),
        &mut *conn,
    )
    .await?;
    for user in users {
        execute(
            sqlx::query(ADD_MEMBER)
                .bind(EventId::new().to_string())
                .bind(now)
                .bind(group)
                .bind(user.to_string()),
            &mut *conn,
        )
        .await?;
    }
    Ok(())
}

impl GroupRepo for SqliteStore {
    async fn insert_group(&self, group: &Group) -> StoreResult<()> {
        let changed = execute(
            sqlx::query(
                "INSERT INTO groups (id, created_at, updated_at, revision, name, source)
                 VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(group.id.to_string())
            .bind(group.created_at)
            .bind(group.updated_at)
            .bind(group.revision)
            .bind(&group.name)
            .bind(&group.source),
            &self.writer,
        )
        .await?;
        if changed == 0 {
            return repeated_insert(self.group_on(&self.writer, group.id).await?, group);
        }
        Ok(())
    }

    async fn group(&self, id: GroupId) -> StoreResult<Option<Group>> {
        self.group_on(&self.readers, id).await
    }

    async fn group_by_name(&self, name: &str) -> StoreResult<Option<Group>> {
        fetch_opt(
            sqlx::query("SELECT * FROM groups WHERE name = ?").bind(name),
            &self.readers,
            group_from,
        )
        .await
    }

    async fn list_groups(&self) -> StoreResult<Vec<Group>> {
        fetch_list(
            sqlx::query("SELECT * FROM groups ORDER BY name"),
            &self.readers,
            group_from,
        )
        .await
    }

    async fn update_group(&self, group: &Group) -> StoreResult<Group> {
        let changed = execute(
            sqlx::query(
                "UPDATE groups SET updated_at = ?, revision = revision + 1, name = ?, source = ?
                 WHERE id = ? AND revision = ?",
            )
            .bind(group.updated_at)
            .bind(&group.name)
            .bind(&group.source)
            .bind(group.id.to_string())
            .bind(group.revision),
            &self.writer,
        )
        .await?;
        if changed == 0 {
            return Err(unmatched(self.group_on(&self.writer, group.id).await?));
        }
        Ok(Group {
            revision: group.revision + 1,
            ..group.clone()
        })
    }

    async fn delete_group(
        &self,
        id: GroupId,
        revision: i64,
    ) -> StoreResult<Vec<(GalaxyId, GalaxyName)>> {
        let id = id.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let stored: Option<(i64, Option<String>)> =
            sqlx::query_as("SELECT revision, server_role FROM groups WHERE id = ?")
                .bind(&id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(map_error)?;
        let held_a_role = match stored {
            None => return Ok(Vec::new()),
            Some((stored, _)) if stored != revision => return Err(StoreError::Conflict),
            Some((_, role)) => role.is_some(),
        };
        for sql in [
            "DELETE FROM group_members WHERE group_id = ?",
            "DELETE FROM access_rules WHERE principal_kind = 'group' AND principal_id = ?",
            "DELETE FROM groups WHERE id = ?",
        ] {
            execute(sqlx::query(sql).bind(&id), &mut *tx).await?;
        }
        let ownerless = super::galaxies::leave_galaxies(&mut tx, "group", &id).await?;
        // A group that held a server role changed what its members may do.
        if held_a_role {
            execute(
                sqlx::query("UPDATE access_revision SET value = value + 1 WHERE id = 1"),
                &mut *tx,
            )
            .await?;
        }
        tx.commit().await.map_err(map_error)?;
        Ok(ownerless)
    }

    async fn add_group_member(&self, group: GroupId, user: UserId, now: Millis) -> StoreResult<()> {
        execute(
            sqlx::query(ADD_MEMBER)
                // Any unique text serves as the row's id; a membership is
                // found by its group and user.
                .bind(EventId::new().to_string())
                .bind(now)
                .bind(group.to_string())
                .bind(user.to_string()),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn remove_group_member(&self, group: GroupId, user: UserId) -> StoreResult<()> {
        execute(
            sqlx::query("DELETE FROM group_members WHERE group_id = ? AND user_id = ?")
                .bind(group.to_string())
                .bind(user.to_string()),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn set_group_members(
        &self,
        group: GroupId,
        users: &[UserId],
        now: Millis,
    ) -> StoreResult<()> {
        let group = group.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        replace_members(&mut tx, &group, users, now).await?;
        tx.commit().await.map_err(map_error)
    }

    async fn list_group_members(&self, group: GroupId) -> StoreResult<Vec<User>> {
        fetch_list(
            sqlx::query(
                "SELECT users.* FROM users
                 JOIN group_members ON group_members.user_id = users.id
                 WHERE group_members.group_id = ?
                 ORDER BY users.name",
            )
            .bind(group.to_string()),
            &self.readers,
            user_from,
        )
        .await
    }

    async fn list_groups_of_user(&self, user: UserId) -> StoreResult<Vec<Group>> {
        fetch_list(
            sqlx::query(
                "SELECT groups.* FROM groups
                 JOIN group_members ON group_members.group_id = groups.id
                 WHERE group_members.user_id = ?
                 ORDER BY groups.name",
            )
            .bind(user.to_string()),
            &self.readers,
            group_from,
        )
        .await
    }

    async fn set_groups_of_user_from(
        &self,
        user: UserId,
        source: &str,
        identity: IdentityId,
        groups: &[GroupId],
        now: Millis,
    ) -> StoreResult<()> {
        let user = user.to_string();
        let wanted = serde_json::to_string(&groups).expect("ids serialise to JSON");
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        // An identity unlinked since the sign-in read it vouches for nothing.
        let linked: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM identities
             WHERE id = ? AND user_id = ? AND provider = ?",
        )
        .bind(identity.to_string())
        .bind(&user)
        .bind(source)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_error)?;
        if linked == 0 {
            return Err(StoreError::Conflict);
        }
        let found: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM groups
             WHERE source = ? AND id IN (SELECT value FROM json_each(?))",
        )
        .bind(source)
        .bind(&wanted)
        .fetch_one(&mut *tx)
        .await
        .map_err(map_error)?;
        let distinct: std::collections::BTreeSet<&GroupId> = groups.iter().collect();
        if usize::try_from(found).ok() != Some(distinct.len()) {
            return Err(StoreError::Conflict);
        }
        // Memberships that stay keep their rows: only the others go.
        execute(
            sqlx::query(
                "DELETE FROM group_members
                 WHERE user_id = ?
                   AND group_id IN (SELECT id FROM groups WHERE source = ?)
                   AND group_id NOT IN (SELECT value FROM json_each(?))",
            )
            .bind(&user)
            .bind(source)
            .bind(&wanted),
            &mut *tx,
        )
        .await?;
        for group in distinct {
            execute(
                sqlx::query(ADD_MEMBER)
                    .bind(EventId::new().to_string())
                    .bind(now)
                    .bind(group.to_string())
                    .bind(&user),
                &mut *tx,
            )
            .await?;
        }
        tx.commit().await.map_err(map_error)
    }

    async fn insert_identity(&self, identity: &Identity) -> StoreResult<()> {
        let changed = execute(
            sqlx::query(
                "INSERT INTO identities (id, created_at, user_id, provider, subject)
                 VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(identity.id.to_string())
            .bind(identity.created_at)
            .bind(identity.user_id.to_string())
            .bind(&identity.provider)
            .bind(&identity.subject),
            &self.writer,
        )
        .await?;
        if changed == 0 {
            let stored = fetch_opt(
                sqlx::query("SELECT * FROM identities WHERE id = ?").bind(identity.id.to_string()),
                &self.writer,
                identity_from,
            )
            .await?;
            return repeated_insert(stored, identity);
        }
        Ok(())
    }

    async fn identity_by_subject(
        &self,
        provider: &str,
        subject: &str,
    ) -> StoreResult<Option<Identity>> {
        fetch_opt(
            sqlx::query("SELECT * FROM identities WHERE provider = ? AND subject = ?")
                .bind(provider)
                .bind(subject),
            &self.readers,
            identity_from,
        )
        .await
    }

    async fn list_identities(&self, user: UserId) -> StoreResult<Vec<Identity>> {
        fetch_list(
            sqlx::query("SELECT * FROM identities WHERE user_id = ? ORDER BY id")
                .bind(user.to_string()),
            &self.readers,
            identity_from,
        )
        .await
    }

    async fn delete_identity(&self, id: IdentityId) -> StoreResult<Vec<String>> {
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let gone = fetch_opt(
            sqlx::query("DELETE FROM identities WHERE id = ? RETURNING *").bind(id.to_string()),
            &mut *tx,
            identity_from,
        )
        .await?;
        let mut left: Vec<String> = Vec::new();
        if let Some(gone) = gone {
            left = fetch_list(
                sqlx::query(
                    "DELETE FROM group_members
                     WHERE user_id = ?1
                       AND group_id IN (SELECT id FROM groups WHERE source = ?2)
                       AND NOT EXISTS (SELECT 1 FROM identities
                                       WHERE user_id = ?1 AND provider = ?2)
                     RETURNING (SELECT name FROM groups WHERE id = group_id) AS name",
                )
                .bind(gone.user_id.to_string())
                .bind(&gone.provider),
                &mut *tx,
                |r| get(r, "name"),
            )
            .await?;
        }
        tx.commit().await.map_err(map_error)?;
        left.sort();
        Ok(left)
    }
}

pub(super) fn token_from(row: &SqliteRow) -> StoreResult<Token> {
    Ok(Token {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        user_id: parsed(row, "user_id")?,
        hash: get(row, "hash")?,
        scopes: json(row, "scopes")?,
        expires_at: get(row, "expires_at")?,
        last_used_at: get(row, "last_used_at")?,
        label: get(row, "label")?,
        interactive: get::<i64>(row, "interactive")? != 0,
        signed_in_at: get(row, "signed_in_at")?,
        form: parsed(row, "form")?,
    })
}

pub(super) fn login_attempt_from(row: &SqliteRow) -> StoreResult<LoginAttempt> {
    Ok(LoginAttempt {
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        user_name: get(row, "user_name")?,
        client_addr: parsed(row, "client_addr")?,
        failures: get(row, "failures")?,
        next_allowed_at: get(row, "next_allowed_at")?,
    })
}

impl TokenRepo for SqliteStore {
    async fn insert_token(&self, token: &Token) -> StoreResult<()> {
        // In one transaction of the writer, so that no delete of a role it
        // names comes between the check and the row.
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        for kind in [RoleKind::Space, RoleKind::Server, RoleKind::Galaxy] {
            let keys = roles_named(&token.scopes, kind);
            super::roles::require_custom_role(&mut tx, role_kind_text(kind), &keys).await?;
        }
        let changed = execute(
            sqlx::query(
                "INSERT INTO tokens (id, created_at, updated_at, revision, user_id, hash, scopes,
                    expires_at, last_used_at, label, interactive, signed_in_at, form)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(token.id.to_string())
            .bind(token.created_at)
            .bind(token.updated_at)
            .bind(token.revision)
            .bind(token.user_id.to_string())
            .bind(&token.hash)
            .bind(serde_json::to_string(&token.scopes).expect("scopes serialise to JSON"))
            .bind(token.expires_at)
            .bind(token.last_used_at)
            .bind(&token.label)
            .bind(i64::from(token.interactive))
            .bind(token.signed_in_at)
            .bind(token.form.as_str()),
            &mut *tx,
        )
        .await?;
        if changed == 0 {
            let stored = fetch_opt(
                sqlx::query("SELECT * FROM tokens WHERE id = ?").bind(token.id.to_string()),
                &mut *tx,
                token_from,
            )
            .await?;
            return repeated_insert(stored, token);
        }
        tx.commit().await.map_err(map_error)?;
        Ok(())
    }

    async fn token(&self, id: TokenId) -> StoreResult<Option<Token>> {
        self.token_on(&self.readers, id).await
    }

    async fn token_by_hash(&self, hash: &str) -> StoreResult<Option<Token>> {
        fetch_opt(
            sqlx::query("SELECT * FROM tokens WHERE hash = ?").bind(hash),
            &self.readers,
            token_from,
        )
        .await
    }

    async fn list_tokens(&self, user: Option<UserId>) -> StoreResult<Vec<Token>> {
        fetch_list(
            sqlx::query("SELECT * FROM tokens WHERE ?1 IS NULL OR user_id = ?1 ORDER BY id")
                .bind(user.map(|u| u.to_string())),
            &self.readers,
            token_from,
        )
        .await
    }

    async fn touch_token(&self, id: TokenId, now: Millis) -> StoreResult<()> {
        execute(
            sqlx::query(
                "UPDATE tokens SET last_used_at = MAX(COALESCE(last_used_at, ?1), ?1)
                 WHERE id = ?2",
            )
            .bind(now)
            .bind(id.to_string()),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn delete_token(&self, id: TokenId) -> StoreResult<()> {
        execute(
            sqlx::query("DELETE FROM tokens WHERE id = ?").bind(id.to_string()),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn delete_credentials_of_user(&self, user: UserId) -> StoreResult<DeletedCredentials> {
        let id = user.to_string();
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let hooks = fetch_list(
            sqlx::query(
                "SELECT * FROM space_hooks WHERE created_by = ? AND kind = 'run'
                 ORDER BY space_id, label, id",
            )
            .bind(&id),
            &mut *tx,
            super::hooks::hook_from,
        )
        .await?;
        execute(
            sqlx::query("DELETE FROM space_hooks WHERE created_by = ? AND kind = 'run'").bind(&id),
            &mut *tx,
        )
        .await?;
        let tokens = execute(
            sqlx::query("DELETE FROM tokens WHERE user_id = ?").bind(&id),
            &mut *tx,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        Ok(DeletedCredentials { tokens, hooks })
    }

    async fn connect_key_known(&self, hash: &str) -> StoreResult<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM tokens WHERE hash = ?1 AND form = 'connect')
                 OR EXISTS (SELECT 1 FROM retired_connect_keys WHERE hash = ?1)",
        )
        .bind(hash)
        .fetch_one(&self.readers)
        .await
        .map_err(map_error)
    }

    async fn delete_expired_tokens(&self, now: Millis) -> StoreResult<u64> {
        execute(
            sqlx::query("DELETE FROM tokens WHERE expires_at <= ? AND form <> 'dashboard'")
                .bind(now),
            &self.writer,
        )
        .await
    }

    async fn login_attempt(
        &self,
        user_name: &str,
        client_addr: IpAddr,
    ) -> StoreResult<Option<LoginAttempt>> {
        fetch_opt(
            sqlx::query("SELECT * FROM login_attempts WHERE user_name = ? AND client_addr = ?")
                .bind(user_name)
                .bind(client_addr.to_string()),
            &self.readers,
            login_attempt_from,
        )
        .await
    }

    async fn put_login_attempt(&self, attempt: &LoginAttempt) -> StoreResult<LoginAttempt> {
        // One statement decides: it inserts the first count, and replaces a
        // stored one only if that is the one the caller read.
        let stored = fetch_opt(
            sqlx::query(
                "INSERT INTO login_attempts (id, created_at, updated_at, revision, user_name,
                    client_addr, failures, next_allowed_at)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, ?7)
                 ON CONFLICT (user_name, client_addr) DO UPDATE SET
                    updated_at = excluded.updated_at,
                    revision = login_attempts.revision + 1,
                    failures = excluded.failures,
                    next_allowed_at = excluded.next_allowed_at
                 WHERE login_attempts.revision = ?8
                 RETURNING *",
            )
            // Any unique text serves as the row's id.
            .bind(EventId::new().to_string())
            .bind(attempt.created_at)
            .bind(attempt.updated_at)
            .bind(&attempt.user_name)
            .bind(attempt.client_addr.to_string())
            .bind(attempt.failures)
            .bind(attempt.next_allowed_at)
            .bind(attempt.revision),
            &self.writer,
            login_attempt_from,
        )
        .await?;
        stored.ok_or(StoreError::Conflict)
    }

    async fn reserve_login_attempt(
        &self,
        user_name: &str,
        client_addr: IpAddr,
        now: Millis,
        policy: AttemptPolicy,
    ) -> StoreResult<LoginReservation> {
        let addr = client_addr.to_string();
        // The writer has one connection, so the read and the write of this
        // transaction are one step for every other attempt.
        let mut tx = self.writer.begin().await.map_err(map_error)?;
        let current = fetch_opt(
            sqlx::query("SELECT * FROM login_attempts WHERE user_name = ? AND client_addr = ?")
                .bind(user_name)
                .bind(&addr),
            &mut *tx,
            login_attempt_from,
        )
        .await?;
        if let Some(row) = &current
            && row.failures >= policy.free_failures
            && now < row.next_allowed_at
        {
            return Ok(LoginReservation::Refused(row.clone()));
        }
        let failures = current.as_ref().map_or(0, |r| r.failures).saturating_add(1);
        let stored = fetch_opt(
            sqlx::query(
                "INSERT INTO login_attempts (id, created_at, updated_at, revision, user_name,
                    client_addr, failures, next_allowed_at)
                 VALUES (?1, ?2, ?2, 1, ?3, ?4, ?5, ?6)
                 ON CONFLICT (user_name, client_addr) DO UPDATE SET
                    updated_at = excluded.updated_at,
                    revision = login_attempts.revision + 1,
                    failures = excluded.failures,
                    next_allowed_at = excluded.next_allowed_at
                 RETURNING *",
            )
            .bind(EventId::new().to_string())
            .bind(now)
            .bind(user_name)
            .bind(&addr)
            .bind(failures)
            .bind(now.saturating_add(policy.delay_after(failures))),
            &mut *tx,
            login_attempt_from,
        )
        .await?;
        tx.commit().await.map_err(map_error)?;
        stored
            .map(LoginReservation::Allowed)
            .ok_or_else(|| StoreError::Unavailable("the sign-in count was not stored".to_owned()))
    }

    async fn delete_login_attempt(&self, user_name: &str, client_addr: IpAddr) -> StoreResult<()> {
        execute(
            sqlx::query("DELETE FROM login_attempts WHERE user_name = ? AND client_addr = ?")
                .bind(user_name)
                .bind(client_addr.to_string()),
            &self.writer,
        )
        .await?;
        Ok(())
    }

    async fn delete_passed_login_attempts(&self, now: Millis) -> StoreResult<u64> {
        execute(
            sqlx::query("DELETE FROM login_attempts WHERE next_allowed_at <= ?").bind(now),
            &self.writer,
        )
        .await
    }
}

impl SqliteStore {
    /// Reads a user on a given pool. After a write, the read uses the
    /// writer, so that it cannot run before the write is visible.
    pub(super) async fn user_on(
        &self,
        pool: &sqlx::SqlitePool,
        id: UserId,
    ) -> StoreResult<Option<User>> {
        sqlx::query("SELECT * FROM users WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(pool)
            .await
            .map_err(map_error)?
            .as_ref()
            .map(user_from)
            .transpose()
    }

    async fn group_on(&self, pool: &sqlx::SqlitePool, id: GroupId) -> StoreResult<Option<Group>> {
        fetch_opt(
            sqlx::query("SELECT * FROM groups WHERE id = ?").bind(id.to_string()),
            pool,
            group_from,
        )
        .await
    }

    async fn token_on(&self, pool: &sqlx::SqlitePool, id: TokenId) -> StoreResult<Option<Token>> {
        fetch_opt(
            sqlx::query("SELECT * FROM tokens WHERE id = ?").bind(id.to_string()),
            pool,
            token_from,
        )
        .await
    }
}
