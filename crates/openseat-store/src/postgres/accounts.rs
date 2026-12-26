//! `users`, `groups`, `group_members`, `identities`, `tokens` and
//! `login_attempts`.

use super::tx::{End, Tx, TxResult};
use super::{PgStore, get, json, parsed, repeated_insert, sql, unmatched};
use crate::model::{
    AttemptPolicy, DeletedCredentials, Group, Identity, IdentityId, LoginAttempt, LoginReservation,
    Millis, ServerRole, Token, UNKNOWN_NOT_WRITTEN, User, role_kind_text, roles_named,
};
use crate::repo::{GroupRepo, StoreError, StoreResult, TokenRepo, UserRepo};
use openseat_types::galaxies::GalaxyName;
use openseat_types::id::{EventId, GalaxyId, GroupId, TokenId, UserId};
use openseat_types::permissions::RoleKind;
use sqlx::postgres::PgRow;
use std::collections::BTreeSet;
use std::net::IpAddr;

/// The scope of the advisory guard of `update_user_keeping_an_admin` (kind
/// K): the set of enabled administrators, which no row owns.
pub(crate) const ADMINISTRATORS: (&str, &str) = ("administrators", "");
/// The guard of `insert_user`: the counter row, changed first.
pub(crate) const NEXT_USER_NUMBER: &str = "UPDATE user_numbers SET last = last + 1 RETURNING last";
/// The guard of `delete_user`: the parent deleted.
pub(crate) const LOCK_USER_TO_DELETE: &str = "SELECT 1 FROM users WHERE id = $1 FOR UPDATE";
/// The second guard of `delete_user`: the user's sessions, in id order.
pub(crate) const LOCK_SESSIONS_OF_USER_TO_DELETE: &str =
    "SELECT id FROM sessions WHERE user_id = $1 ORDER BY id FOR UPDATE";
/// The guard of a decision that a user owns.
pub(crate) const LOCK_USER: &str = "SELECT 1 FROM users WHERE id = $1 FOR NO KEY UPDATE";
/// The guard of `delete_identity`: the user the identity belongs to, who
/// owns its identities and its memberships.
pub(crate) const LOCK_USER_OF_IDENTITY: &str = "SELECT 1 FROM users
    WHERE id = (SELECT user_id FROM identities WHERE id = $1) FOR NO KEY UPDATE";
/// The guard of `delete_group`.
pub(crate) const LOCK_GROUP_TO_DELETE: &str = "SELECT 1 FROM groups WHERE id = $1 FOR UPDATE";
/// The guard of `set_group_members`.
pub(crate) const LOCK_GROUP: &str = "SELECT 1 FROM groups WHERE id = $1 FOR NO KEY UPDATE";
/// The first statement of a counter of sign-in attempts: the row, if it is
/// absent, with nothing counted. It is then locked.
pub(crate) const PLACE_LOGIN_ATTEMPT: &str = "INSERT INTO login_attempts (id, created_at,
        updated_at, revision, user_name, client_addr, failures, next_allowed_at)
    VALUES ($1, $2, $2, 0, $3, $4, 0, $2)
    ON CONFLICT (user_name, client_addr) DO NOTHING";
pub(crate) const LOCK_LOGIN_ATTEMPT: &str =
    "SELECT 1 FROM login_attempts WHERE user_name = $1 AND client_addr = $2 FOR UPDATE";
/// A counter as stored; a row of revision 0 is one placed by this
/// transaction, with nothing counted yet.
pub(crate) const LOGIN_ATTEMPT: &str =
    "SELECT * FROM login_attempts WHERE user_name = $1 AND client_addr = $2";
/// Counts one attempt in a locked row.
pub(crate) const COUNT_LOGIN_ATTEMPT: &str = "UPDATE login_attempts SET updated_at = $3,
        revision = revision + 1, failures = $4, next_allowed_at = $5
    WHERE user_name = $1 AND client_addr = $2
    RETURNING *";

const USER: &str = "SELECT * FROM users WHERE id = $1";
const GROUP: &str = "SELECT * FROM groups WHERE id = $1";
const TOKEN: &str = "SELECT * FROM tokens WHERE id = $1";
const IDENTITY: &str = "SELECT * FROM identities WHERE id = $1";
const REVISION_OF_USER: &str = "SELECT revision FROM users WHERE id = $1";
const REVISION_AND_ROLE_OF_GROUP: &str = "SELECT revision, server_role FROM groups WHERE id = $1";

const ADD_MEMBER: &str = "INSERT INTO group_members (id, created_at, group_id, user_id)
     VALUES ($1, $2, $3, $4)
     ON CONFLICT (group_id, user_id) DO NOTHING";

pub(super) fn user_from(row: &PgRow) -> StoreResult<User> {
    Ok(User {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        name: get(row, "name")?,
        email: get(row, "email")?,
        role: ServerRole::from_stored(&get::<String, _>(row, "role")?),
        password_hash: get(row, "password_hash")?,
        must_change_password: get(row, "must_change_password")?,
        otp_expires_at: get(row, "otp_expires_at")?,
        disabled: get(row, "disabled")?,
        mail_off: get(row, "mail_off")?,
        email_verified: get(row, "email_verified")?,
    })
}

fn group_from(row: &PgRow) -> StoreResult<Group> {
    Ok(Group {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        updated_at: get(row, "updated_at")?,
        revision: get(row, "revision")?,
        name: get(row, "name")?,
        source: get(row, "source")?,
    })
}

pub(super) fn identity_from(row: &PgRow) -> StoreResult<Identity> {
    Ok(Identity {
        id: parsed(row, "id")?,
        created_at: get(row, "created_at")?,
        user_id: parsed(row, "user_id")?,
        provider: get(row, "provider")?,
        subject: get(row, "subject")?,
    })
}

pub(super) fn token_from(row: &PgRow) -> StoreResult<Token> {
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
        interactive: get(row, "interactive")?,
        signed_in_at: get(row, "signed_in_at")?,
        form: parsed(row, "form")?,
    })
}

pub(super) fn login_attempt_from(row: &PgRow) -> StoreResult<LoginAttempt> {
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

fn revision_from(row: &PgRow) -> StoreResult<i64> {
    get(row, "revision")
}

/// Ids as the texts they are stored as.
pub(super) fn texts<T: ToString>(ids: &[T]) -> Vec<String> {
    ids.iter().map(ToString::to_string).collect()
}

/// The keys of a role an administrator made, to be found in `roles`.
fn custom_keys(role: ServerRole) -> Vec<String> {
    match role {
        ServerRole::Custom(id) => vec![id.to_string()],
        _ => Vec::new(),
    }
}

impl UserRepo for PgStore {
    async fn insert_user(&self, user: &User) -> StoreResult<()> {
        let role = user
            .role
            .key()
            .ok_or(StoreError::Invalid(UNKNOWN_NOT_WRITTEN))?
            .into_owned();
        let custom = custom_keys(user.role);
        with_retry!(self, "insert_user", |tx| {
            // The counter's row is changed first, which holds every other
            // insert at it: numbers are given in order. A repeated insert
            // rolls back and uses none.
            let number: i64 = tx.one(sql(NEXT_USER_NUMBER), |r| get(r, "last")).await?;
            // A role an administrator made is held in place against its
            // deletion until this commits.
            tx.lock_keys_shared(&[super::roles::ROLES]).await?;
            super::roles::require_custom_role(tx, "server", &custom).await?;
            let changed = tx
                .execute(
                    sql(
                        "INSERT INTO users (id, created_at, updated_at, revision, name, email,
                        role, password_hash, must_change_password, otp_expires_at, disabled,
                        mail_off, email_verified, number)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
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
                    .bind(number),
                )
                .await?;
            if changed == 0 {
                let stored = tx
                    .optional(sql(USER).bind(user.id.to_string()), user_from)
                    .await?;
                return Ok(End::Rollback(repeated_insert(stored, user)));
            }
            Ok(End::Commit(Ok(())))
        })?
    }

    async fn user(&self, id: UserId) -> StoreResult<Option<User>> {
        self.fetch_opt(sql(USER).bind(id.to_string()), user_from)
            .await
    }

    async fn user_by_name(&self, name: &str) -> StoreResult<Option<User>> {
        self.fetch_opt(
            sql("SELECT * FROM users WHERE name = $1").bind(name),
            user_from,
        )
        .await
    }

    async fn list_users(&self) -> StoreResult<Vec<User>> {
        self.fetch_list(sql("SELECT * FROM users ORDER BY name"), user_from)
            .await
    }

    async fn list_users_numbered(&self) -> StoreResult<Vec<(User, Option<i64>)>> {
        self.fetch_list(sql("SELECT * FROM users ORDER BY name"), |row| {
            Ok((user_from(row)?, get(row, "number")?))
        })
        .await
    }

    async fn update_user(&self, user: &User) -> StoreResult<User> {
        let role = user.role.key().map(std::borrow::Cow::into_owned);
        let custom = custom_keys(user.role);
        with_retry!(self, "update_user", |tx| {
            tx.guard_keys_shared(&[super::roles::ROLES]).await?;
            super::roles::require_custom_role(tx, "server", &custom).await?;
            let changed = tx
                .execute(
                    sql(
                        "UPDATE users SET updated_at = $1, revision = revision + 1, name = $2,
                        email = $3, role = COALESCE($4, role), password_hash = $5, must_change_password = $6,
                        otp_expires_at = $7, disabled = $8, mail_off = $9, email_verified = $10
                     WHERE id = $11 AND revision = $12",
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
                    .bind(user.revision),
                )
                .await?;
            if changed == 0 {
                let stored = tx
                    .optional(sql(USER).bind(user.id.to_string()), user_from)
                    .await?;
                return Err(unmatched(stored).into());
            }
            if user.disabled {
                super::galaxies::lock_galaxies_of(tx, "user", &user.id.to_string()).await?;
            }
            Ok(End::Commit(User {
                revision: user.revision + 1,
                ..user.clone()
            }))
        })
    }

    async fn update_user_keeping_an_admin(&self, user: &User) -> StoreResult<User> {
        let role = user.role.key().map(std::borrow::Cow::into_owned);
        let custom = custom_keys(user.role);
        let gives_admin = user.role == ServerRole::Admin && !user.disabled;
        with_retry!(self, "update_user_keeping_an_admin", |tx| {
            // Every change that may take an administrator away goes one at
            // a time: the count below is of rows no other such change is
            // writing.
            tx.guard_keys(&[ADMINISTRATORS]).await?;
            tx.lock_keys_shared(&[super::roles::ROLES]).await?;
            super::roles::require_custom_role(tx, "server", &custom).await?;
            let changed = tx
                .execute(
                    sql(
                        "UPDATE users SET updated_at = $1, revision = revision + 1, name = $2,
                        email = $3, role = COALESCE($4, role), password_hash = $5, must_change_password = $6,
                        otp_expires_at = $7, disabled = $8, mail_off = $9, email_verified = $10
                     WHERE id = $11 AND revision = $12
                       AND (NOT (role = 'admin' AND NOT disabled) OR $13
                            OR EXISTS (SELECT 1 FROM users o WHERE o.id <> users.id
                                       AND o.role = 'admin' AND NOT o.disabled))",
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
                    .bind(gives_admin),
                )
                .await?;
            if changed == 0 {
                let stored = tx
                    .optional(sql(USER).bind(user.id.to_string()), user_from)
                    .await?;
                return Err(match stored {
                    Some(s) if s.revision == user.revision => StoreError::InUse,
                    other => unmatched(other),
                }
                .into());
            }
            if user.disabled {
                super::galaxies::lock_galaxies_of(tx, "user", &user.id.to_string()).await?;
            }
            Ok(End::Commit(User {
                revision: user.revision + 1,
                ..user.clone()
            }))
        })
    }

    async fn user_number(&self, id: UserId) -> StoreResult<Option<i64>> {
        let number = self
            .fetch_opt(
                sql("SELECT number FROM users WHERE id = $1").bind(id.to_string()),
                |row| get::<Option<i64>, _>(row, "number"),
            )
            .await?;
        Ok(number.flatten())
    }

    async fn delete_user(
        &self,
        id: UserId,
        revision: i64,
    ) -> StoreResult<Vec<(GalaxyId, GalaxyName)>> {
        let id = id.to_string();
        with_retry!(self, "delete_user", |tx| {
            delete_user_in(tx, &id, revision, false).await
        })
    }

    async fn delete_user_keeping_an_admin(
        &self,
        id: UserId,
        revision: i64,
    ) -> StoreResult<Vec<(GalaxyId, GalaxyName)>> {
        let id = id.to_string();
        with_retry!(self, "delete_user_keeping_an_admin", |tx| {
            // Every change that may take an administrator away goes one at
            // a time, with `update_user_keeping_an_admin`: the count below
            // is of rows no other such change is writing.
            tx.guard_keys(&[ADMINISTRATORS]).await?;
            delete_user_in(tx, &id, revision, true).await
        })
    }
}

/// The body of `delete_user` and of `delete_user_keeping_an_admin`, after
/// the guard of the second.
async fn delete_user_in(
    tx: &mut Tx<'_>,
    id: &str,
    revision: i64,
    keep_an_admin: bool,
) -> TxResult<End<Vec<(GalaxyId, GalaxyName)>>> {
    // The user locked to be deleted: no row that refers to it can be
    // inserted meanwhile.
    tx.guard_row(sql(LOCK_USER_TO_DELETE).bind(id)).await?;
    match tx
        .optional(sql(REVISION_OF_USER).bind(id), revision_from)
        .await?
    {
        None => return Ok(End::Rollback(Vec::new())),
        Some(stored) if stored != revision => return Err(StoreError::Conflict.into()),
        Some(_) => {}
    }
    if keep_an_admin {
        let last = tx
            .optional(
                sql("SELECT revision FROM users u WHERE u.id = $1
                        AND u.role = 'admin' AND NOT u.disabled
                        AND NOT EXISTS (SELECT 1 FROM users o WHERE o.id <> u.id
                                        AND o.role = 'admin' AND NOT o.disabled)")
                .bind(id),
                revision_from,
            )
            .await?;
        if last.is_some() {
            return Err(StoreError::LastAdministrator.into());
        }
    }
    // The user's sessions locked too: a content session or a code refers to
    // a session, not to the user, so the user's lock does not hold them
    // back. No session can be added now.
    tx.lock_ids(sql(LOCK_SESSIONS_OF_USER_TO_DELETE).bind(id))
        .await?;
    // The galaxies before the tokens: the delete of a galaxy role takes
    // them in this order.
    super::galaxies::lock_galaxies_of(tx, "user", id).await?;
    for text in [
        "DELETE FROM auth_codes
         WHERE session_id IN (SELECT id FROM sessions WHERE user_id = $1)",
        "DELETE FROM content_sessions
         WHERE session_id IN (SELECT id FROM sessions WHERE user_id = $1)",
        "DELETE FROM sessions WHERE user_id = $1",
        "DELETE FROM tokens WHERE user_id = $1",
        // The run hooks of the account go with its tokens (webhooks, C21).
        // A run hook is written under `KEY SHARE` of its creator's row, so
        // that none is made while this account is deleted. A push hook acts
        // as nobody and stays.
        "DELETE FROM space_hooks WHERE created_by = $1 AND kind = 'run'",
        "DELETE FROM group_members WHERE user_id = $1",
        "DELETE FROM identities WHERE user_id = $1",
        "DELETE FROM device_codes WHERE user_id = $1",
        "DELETE FROM access_rules WHERE principal_kind = 'user' AND principal_id = $1",
        "DELETE FROM grants WHERE user_id = $1",
        "DELETE FROM connections WHERE user_id = $1",
        "DELETE FROM sources WHERE set_by = $1",
        // An offer is stored under `KEY SHARE` of the row of its account.
        "DELETE FROM space_offers WHERE to_user = $1",
    ] {
        tx.execute(sql(text).bind(id)).await?;
    }
    let ownerless = super::galaxies::leave_galaxies(tx, "user", id).await?;
    // Fails, and undoes the above, while a space, deployment, change or run
    // refers to the account.
    tx.execute(sql("DELETE FROM users WHERE id = $1").bind(id))
        .await?;
    Ok(End::Commit(ownerless))
}

/// Makes `users` the members of the group, in the caller's transaction.
/// Members that stay keep their rows: only the others are removed.
pub(super) async fn replace_members(
    tx: &mut Tx<'_>,
    group: &str,
    users: &[String],
    now: Millis,
) -> TxResult<()> {
    tx.execute(
        sql("DELETE FROM group_members WHERE group_id = $1 AND user_id <> ALL($2)")
            .bind(group.to_owned())
            .bind(users.to_vec()),
    )
    .await?;
    for user in users {
        tx.execute(
            sql(ADD_MEMBER)
                .bind(EventId::new().to_string())
                .bind(now)
                .bind(group.to_owned())
                .bind(user.clone()),
        )
        .await?;
    }
    Ok(())
}

impl GroupRepo for PgStore {
    async fn insert_group(&self, group: &Group) -> StoreResult<()> {
        with_retry!(self, "insert_group", |tx| {
            let changed = tx
                .execute(
                    sql(
                        "INSERT INTO groups (id, created_at, updated_at, revision, name, source)
                     VALUES ($1, $2, $3, $4, $5, $6)
                     ON CONFLICT (id) DO NOTHING",
                    )
                    .bind(group.id.to_string())
                    .bind(group.created_at)
                    .bind(group.updated_at)
                    .bind(group.revision)
                    .bind(&group.name)
                    .bind(&group.source),
                )
                .await?;
            if changed == 0 {
                let stored = tx
                    .optional(sql(GROUP).bind(group.id.to_string()), group_from)
                    .await?;
                return Ok(End::Commit(repeated_insert(stored, group)));
            }
            Ok(End::Commit(Ok(())))
        })?
    }

    async fn group(&self, id: GroupId) -> StoreResult<Option<Group>> {
        self.fetch_opt(sql(GROUP).bind(id.to_string()), group_from)
            .await
    }

    async fn group_by_name(&self, name: &str) -> StoreResult<Option<Group>> {
        self.fetch_opt(
            sql("SELECT * FROM groups WHERE name = $1").bind(name),
            group_from,
        )
        .await
    }

    async fn list_groups(&self) -> StoreResult<Vec<Group>> {
        self.fetch_list(sql("SELECT * FROM groups ORDER BY name"), group_from)
            .await
    }

    async fn update_group(&self, group: &Group) -> StoreResult<Group> {
        with_retry!(self, "update_group", |tx| {
            let changed = tx
                .execute(
                    sql(
                        "UPDATE groups SET updated_at = $1, revision = revision + 1, name = $2,
                        source = $3
                     WHERE id = $4 AND revision = $5",
                    )
                    .bind(group.updated_at)
                    .bind(&group.name)
                    .bind(&group.source)
                    .bind(group.id.to_string())
                    .bind(group.revision),
                )
                .await?;
            if changed == 0 {
                let stored = tx
                    .optional(sql(GROUP).bind(group.id.to_string()), group_from)
                    .await?;
                return Err(unmatched(stored).into());
            }
            Ok(End::Commit(Group {
                revision: group.revision + 1,
                ..group.clone()
            }))
        })
    }

    async fn delete_group(
        &self,
        id: GroupId,
        revision: i64,
    ) -> StoreResult<Vec<(GalaxyId, GalaxyName)>> {
        let id = id.to_string();
        with_retry!(self, "delete_group", |tx| {
            tx.guard_row(sql(LOCK_GROUP_TO_DELETE).bind(&id)).await?;
            // The row is locked: what it holds cannot change before the
            // delete.
            let held_a_role = match tx
                .optional(sql(REVISION_AND_ROLE_OF_GROUP).bind(&id), |row| {
                    Ok((
                        get::<i64, _>(row, "revision")?,
                        get::<Option<String>, _>(row, "server_role")?,
                    ))
                })
                .await?
            {
                None => return Ok(End::Rollback(Vec::new())),
                Some((stored, _)) if stored != revision => {
                    return Err(StoreError::Conflict.into());
                }
                Some((_, role)) => role.is_some(),
            };
            super::galaxies::lock_galaxies_of(tx, "group", &id).await?;
            for text in [
                "DELETE FROM group_members WHERE group_id = $1",
                "DELETE FROM access_rules WHERE principal_kind = 'group' AND principal_id = $1",
                "DELETE FROM groups WHERE id = $1",
            ] {
                tx.execute(sql(text).bind(&id)).await?;
            }
            let ownerless = super::galaxies::leave_galaxies(tx, "group", &id).await?;
            // A group that held a server role changed what its members may
            // do. The row of the access revision is locked last.
            if held_a_role {
                tx.execute(sql(
                    "UPDATE access_revision SET value = value + 1 WHERE id = 1",
                ))
                .await?;
            }
            Ok(End::Commit(ownerless))
        })
    }

    async fn add_group_member(&self, group: GroupId, user: UserId, now: Millis) -> StoreResult<()> {
        with_retry!(self, "add_group_member", |tx| {
            tx.execute(
                sql(ADD_MEMBER)
                    // Any unique text serves as the row's id; a membership
                    // is found by its group and user.
                    .bind(EventId::new().to_string())
                    .bind(now)
                    .bind(group.to_string())
                    .bind(user.to_string()),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn remove_group_member(&self, group: GroupId, user: UserId) -> StoreResult<()> {
        with_retry!(self, "remove_group_member", |tx| {
            tx.execute(
                sql("DELETE FROM group_members WHERE group_id = $1 AND user_id = $2")
                    .bind(group.to_string())
                    .bind(user.to_string()),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn set_group_members(
        &self,
        group: GroupId,
        users: &[UserId],
        now: Millis,
    ) -> StoreResult<()> {
        let group = group.to_string();
        let wanted = texts(users);
        with_retry!(self, "set_group_members", |tx| {
            // The group owns its members: two replacements at once end as
            // one of them, never as a mixture.
            tx.guard_row(sql(LOCK_GROUP).bind(&group)).await?;
            replace_members(tx, &group, &wanted, now).await?;
            Ok(End::Commit(()))
        })
    }

    async fn list_group_members(&self, group: GroupId) -> StoreResult<Vec<User>> {
        self.fetch_list(
            sql("SELECT users.* FROM users
                 JOIN group_members ON group_members.user_id = users.id
                 WHERE group_members.group_id = $1
                 ORDER BY users.name")
            .bind(group.to_string()),
            user_from,
        )
        .await
    }

    async fn list_groups_of_user(&self, user: UserId) -> StoreResult<Vec<Group>> {
        self.fetch_list(
            sql("SELECT groups.* FROM groups
                 JOIN group_members ON group_members.group_id = groups.id
                 WHERE group_members.user_id = $1
                 ORDER BY groups.name")
            .bind(user.to_string()),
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
        let distinct: Vec<String> = texts(groups)
            .into_iter()
            .collect::<BTreeSet<String>>()
            .into_iter()
            .collect();
        with_retry!(self, "set_groups_of_user_from", |tx| {
            // The user owns its memberships.
            tx.guard_row(sql(LOCK_USER).bind(&user)).await?;
            // An identity unlinked since the sign-in read it vouches for
            // nothing.
            let linked: i64 = tx
                .one(
                    sql("SELECT COUNT(*) AS found FROM identities
                         WHERE id = $1 AND user_id = $2 AND provider = $3")
                    .bind(identity.to_string())
                    .bind(&user)
                    .bind(source),
                    |r| get(r, "found"),
                )
                .await?;
            if linked == 0 {
                return Err(StoreError::Conflict.into());
            }
            let found: i64 = tx
                .one(
                    sql("SELECT COUNT(*) AS found FROM groups
                         WHERE source = $1 AND id = ANY($2)")
                    .bind(source)
                    .bind(&distinct),
                    |r| get(r, "found"),
                )
                .await?;
            if usize::try_from(found).ok() != Some(distinct.len()) {
                return Err(StoreError::Conflict.into());
            }
            // Memberships that stay keep their rows: only the others go.
            tx.execute(
                sql("DELETE FROM group_members
                     WHERE user_id = $1
                       AND group_id IN (SELECT id FROM groups WHERE source = $2)
                       AND group_id <> ALL($3)")
                .bind(&user)
                .bind(source)
                .bind(&distinct),
            )
            .await?;
            for group in &distinct {
                tx.execute(
                    sql(ADD_MEMBER)
                        .bind(EventId::new().to_string())
                        .bind(now)
                        .bind(group)
                        .bind(&user),
                )
                .await?;
            }
            Ok(End::Commit(()))
        })
    }

    async fn insert_identity(&self, identity: &Identity) -> StoreResult<()> {
        with_retry!(self, "insert_identity", |tx| {
            let changed = tx
                .execute(
                    sql(
                        "INSERT INTO identities (id, created_at, user_id, provider, subject)
                     VALUES ($1, $2, $3, $4, $5)
                     ON CONFLICT (id) DO NOTHING",
                    )
                    .bind(identity.id.to_string())
                    .bind(identity.created_at)
                    .bind(identity.user_id.to_string())
                    .bind(&identity.provider)
                    .bind(&identity.subject),
                )
                .await?;
            if changed == 0 {
                let stored = tx
                    .optional(sql(IDENTITY).bind(identity.id.to_string()), identity_from)
                    .await?;
                return Ok(End::Commit(repeated_insert(stored, identity)));
            }
            Ok(End::Commit(Ok(())))
        })?
    }

    async fn identity_by_subject(
        &self,
        provider: &str,
        subject: &str,
    ) -> StoreResult<Option<Identity>> {
        self.fetch_opt(
            sql("SELECT * FROM identities WHERE provider = $1 AND subject = $2")
                .bind(provider)
                .bind(subject),
            identity_from,
        )
        .await
    }

    async fn list_identities(&self, user: UserId) -> StoreResult<Vec<Identity>> {
        self.fetch_list(
            sql("SELECT * FROM identities WHERE user_id = $1 ORDER BY id").bind(user.to_string()),
            identity_from,
        )
        .await
    }

    async fn delete_identity(&self, id: IdentityId) -> StoreResult<Vec<String>> {
        with_retry!(self, "delete_identity", |tx| {
            // Of two removals at once, the second sees what the first left.
            tx.guard_row(sql(LOCK_USER_OF_IDENTITY).bind(id.to_string()))
                .await?;
            let gone = tx
                .optional(
                    sql("DELETE FROM identities WHERE id = $1 RETURNING *").bind(id.to_string()),
                    identity_from,
                )
                .await?;
            let mut left: Vec<String> = Vec::new();
            if let Some(gone) = gone {
                left = tx
                    .all(
                        sql("DELETE FROM group_members
                         WHERE user_id = $1
                           AND group_id IN (SELECT id FROM groups WHERE source = $2)
                           AND NOT EXISTS (SELECT 1 FROM identities
                                           WHERE user_id = $1 AND provider = $2)
                         RETURNING (SELECT name FROM groups WHERE id = group_id) AS name")
                        .bind(gone.user_id.to_string())
                        .bind(&gone.provider),
                        |r| get(r, "name"),
                    )
                    .await?;
            }
            left.sort();
            Ok(End::Commit(left))
        })
    }
}

impl TokenRepo for PgStore {
    async fn insert_token(&self, token: &Token) -> StoreResult<()> {
        let scopes = serde_json::to_string(&token.scopes).expect("scopes serialise to JSON");
        let named = [RoleKind::Space, RoleKind::Server, RoleKind::Galaxy]
            .map(|kind| (role_kind_text(kind), roles_named(&token.scopes, kind)));
        with_retry!(self, "insert_token", |tx| {
            // The roles the token names are held in place against their
            // deletion until this commits.
            tx.guard_keys_shared(&[super::roles::ROLES]).await?;
            for (kind, keys) in &named {
                super::roles::require_custom_role(tx, kind, keys).await?;
            }
            let changed = tx
                .execute(
                    sql(
                        "INSERT INTO tokens (id, created_at, updated_at, revision, user_id, hash,
                        scopes, expires_at, last_used_at, label, interactive, signed_in_at, form)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
                     ON CONFLICT (id) DO NOTHING",
                    )
                    .bind(token.id.to_string())
                    .bind(token.created_at)
                    .bind(token.updated_at)
                    .bind(token.revision)
                    .bind(token.user_id.to_string())
                    .bind(&token.hash)
                    .bind(&scopes)
                    .bind(token.expires_at)
                    .bind(token.last_used_at)
                    .bind(&token.label)
                    .bind(token.interactive)
                    .bind(token.signed_in_at)
                    .bind(token.form.as_str()),
                )
                .await?;
            if changed == 0 {
                let stored = tx
                    .optional(sql(TOKEN).bind(token.id.to_string()), token_from)
                    .await?;
                return Ok(End::Commit(repeated_insert(stored, token)));
            }
            Ok(End::Commit(Ok(())))
        })?
    }

    async fn token(&self, id: TokenId) -> StoreResult<Option<Token>> {
        self.fetch_opt(sql(TOKEN).bind(id.to_string()), token_from)
            .await
    }

    async fn token_by_hash(&self, hash: &str) -> StoreResult<Option<Token>> {
        self.fetch_opt(
            sql("SELECT * FROM tokens WHERE hash = $1").bind(hash),
            token_from,
        )
        .await
    }

    async fn list_tokens(&self, user: Option<UserId>) -> StoreResult<Vec<Token>> {
        self.fetch_list(
            sql("SELECT * FROM tokens WHERE $1::text IS NULL OR user_id = $1 ORDER BY id")
                .bind(user.map(|u| u.to_string())),
            token_from,
        )
        .await
    }

    async fn touch_token(&self, id: TokenId, now: Millis) -> StoreResult<()> {
        with_retry!(self, "touch_token", |tx| {
            tx.execute(
                sql(
                    "UPDATE tokens SET last_used_at = GREATEST(COALESCE(last_used_at, $1), $1)
                     WHERE id = $2",
                )
                .bind(now)
                .bind(id.to_string()),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn delete_token(&self, id: TokenId) -> StoreResult<()> {
        with_retry!(self, "delete_token", |tx| {
            tx.execute(sql("DELETE FROM tokens WHERE id = $1").bind(id.to_string()))
                .await?;
            Ok(End::Commit(()))
        })
    }

    async fn delete_credentials_of_user(&self, user: UserId) -> StoreResult<DeletedCredentials> {
        with_retry!(self, "delete_credentials_of_user", |tx| {
            // One statement answers the hooks it deletes, as they were.
            let hooks = tx
                .all(
                    sql(
                        "DELETE FROM space_hooks WHERE created_by = $1 AND kind = 'run'
                         RETURNING *",
                    )
                    .bind(user.to_string()),
                    super::hooks::hook_from,
                )
                .await?;
            let tokens = tx
                .execute(sql("DELETE FROM tokens WHERE user_id = $1").bind(user.to_string()))
                .await?;
            let mut hooks = hooks;
            hooks.sort_by(|a, b| (a.space_id, &a.label, a.id).cmp(&(b.space_id, &b.label, b.id)));
            Ok(End::Commit(DeletedCredentials { tokens, hooks }))
        })
    }

    async fn connect_key_known(&self, hash: &str) -> StoreResult<bool> {
        self.fetch_one(
            sql(
                "SELECT EXISTS (SELECT 1 FROM tokens WHERE hash = $1 AND form = 'connect')
                     OR EXISTS (SELECT 1 FROM retired_connect_keys WHERE hash = $1) AS known",
            )
            .bind(hash),
            |row| get(row, "known"),
        )
        .await
    }

    async fn delete_expired_tokens(&self, now: Millis) -> StoreResult<u64> {
        with_retry!(self, "delete_expired_tokens", |tx| {
            let n = tx
                .execute(
                    sql("DELETE FROM tokens WHERE expires_at <= $1 AND form <> 'dashboard'")
                        .bind(now),
                )
                .await?;
            Ok(End::Commit(n))
        })
    }

    async fn login_attempt(
        &self,
        user_name: &str,
        client_addr: IpAddr,
    ) -> StoreResult<Option<LoginAttempt>> {
        // A row of revision 0 is never committed: it is placed and
        // counted in one transaction.
        self.fetch_opt(
            sql(LOGIN_ATTEMPT)
                .bind(user_name)
                .bind(client_addr.to_string()),
            login_attempt_from,
        )
        .await
    }

    async fn put_login_attempt(&self, attempt: &LoginAttempt) -> StoreResult<LoginAttempt> {
        // One statement decides: it inserts the first count, and replaces
        // a stored one only if that is the one the caller read.
        let stored = with_retry!(self, "put_login_attempt", |tx| {
            let stored = tx
                .optional(
                    sql(
                        "INSERT INTO login_attempts (id, created_at, updated_at, revision,
                        user_name, client_addr, failures, next_allowed_at)
                     VALUES ($1, $2, $3, 1, $4, $5, $6, $7)
                     ON CONFLICT (user_name, client_addr) DO UPDATE SET
                        updated_at = EXCLUDED.updated_at,
                        revision = login_attempts.revision + 1,
                        failures = EXCLUDED.failures,
                        next_allowed_at = EXCLUDED.next_allowed_at
                     WHERE login_attempts.revision = $8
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
                    login_attempt_from,
                )
                .await?;
            Ok(End::Commit(stored))
        })?;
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
        with_retry!(self, "reserve_login_attempt", |tx| {
            // The counter is made if it is absent, then locked: of any
            // number of attempts at once, each counts on what the one
            // before it wrote.
            tx.execute(
                sql(PLACE_LOGIN_ATTEMPT)
                    .bind(EventId::new().to_string())
                    .bind(now)
                    .bind(user_name)
                    .bind(&addr),
            )
            .await?;
            tx.guard_row(sql(LOCK_LOGIN_ATTEMPT).bind(user_name).bind(&addr))
                .await?;
            let Some(current) = tx
                .optional(
                    sql(LOGIN_ATTEMPT).bind(user_name).bind(&addr),
                    login_attempt_from,
                )
                .await?
            else {
                // The counter went between its placing and its lock: a
                // sign-in or the retention deleted it. Run again.
                return Err(super::tx::TxError::Retry(super::tx::COUNTER_GONE));
            };
            if current.revision > 0
                && current.failures >= policy.free_failures
                && now < current.next_allowed_at
            {
                // Nothing is counted, and a row placed here goes.
                return Ok(End::Rollback(LoginReservation::Refused(current)));
            }
            let failures = current.failures.saturating_add(1);
            let stored = tx
                .one(
                    sql(COUNT_LOGIN_ATTEMPT)
                        .bind(user_name)
                        .bind(&addr)
                        .bind(now)
                        .bind(failures)
                        .bind(now.saturating_add(policy.delay_after(failures))),
                    login_attempt_from,
                )
                .await?;
            Ok(End::Commit(LoginReservation::Allowed(stored)))
        })
    }

    async fn delete_login_attempt(&self, user_name: &str, client_addr: IpAddr) -> StoreResult<()> {
        with_retry!(self, "delete_login_attempt", |tx| {
            tx.execute(
                sql("DELETE FROM login_attempts WHERE user_name = $1 AND client_addr = $2")
                    .bind(user_name)
                    .bind(client_addr.to_string()),
            )
            .await?;
            Ok(End::Commit(()))
        })
    }

    async fn delete_passed_login_attempts(&self, now: Millis) -> StoreResult<u64> {
        with_retry!(self, "delete_passed_login_attempts", |tx| {
            let n = tx
                .execute(sql("DELETE FROM login_attempts WHERE next_allowed_at <= $1").bind(now))
                .await?;
            Ok(End::Commit(n))
        })
    }
}
