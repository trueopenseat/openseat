//! Changes to users, groups and the access of spaces. Each checks that
//! the actor may make it, applies it to the cache at once, and records an
//! event.

use crate::access::{self, SpaceAccess};
use crate::galaxies::Ownerless;
use crate::local::{ONE_TIME_PASSWORD_LIFE, OneTimePassword};
use crate::permissions::Act;
use crate::{Auth, Principal, db};
use openseat_store::model::{
    AccessRule, Group, GroupWrite, LOCAL_SOURCE, Owner, Principal as RulePrincipal, ServerRole,
    Space, SpaceRole, User,
};
use openseat_store::repo::{Store, StoreError};
use openseat_types::galaxies::OWNER_PREFIX;
use openseat_types::id::{GroupId, SpaceId, UserId};
use openseat_types::permissions::Perm;
use openseat_types::project::Visibility;
use openseat_types::{Error, ErrorCode, Result};
use serde_json::json;
use std::collections::HashSet;

/// A partial change to an account: a field that is `None` is left alone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UserChange {
    /// `Some(None)` removes the email address.
    pub email: Option<Option<String>>,
    pub role: Option<ServerRole>,
    /// Disabling ends the user's sessions and content sessions.
    pub disabled: Option<bool>,
}

/// User and group names: 1 to 64 letters, digits, `.`, `_`, `-` or `@`,
/// starting with a letter or digit.
pub(crate) fn check_name(what: &str, name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'));
    if ok {
        Ok(())
    } else {
        Err(Error::new(
            ErrorCode::RequestInvalid,
            format!(
                "`{name}` cannot be a {what} name. Use 1 to 64 letters, digits, `.`, `_`, `-` \
                 or `@`, starting with a letter or digit."
            ),
        ))
    }
}

/// Whether a new account may have this name: not one that starts with
/// `galaxy:`, which the API shows as the owner of a galaxy's space.
pub(crate) fn check_account_name(name: &str) -> Result<()> {
    if name.starts_with(OWNER_PREFIX) {
        return Err(Error::new(
            ErrorCode::RequestInvalid,
            format!(
                "`{name}` cannot be a user name: what starts with `{OWNER_PREFIX}` stands for \
                 a galaxy that owns a space. Choose another name."
            ),
        ));
    }
    check_name("user", name)
}

/// Refuses unless the actor holds the server permission `perm` and the
/// credential's scope covers it.
pub(crate) fn require(actor: &Principal, perm: Perm) -> Result<()> {
    let holds = access::server_permissions(&actor.subject()).contains(perm);
    let covered = actor.grant().covers(None).contains(perm);
    if holds && covered {
        Ok(())
    } else {
        Err(Error::new(
            ErrorCode::AuthForbidden,
            format!(
                "You need the permission `{perm}` to do this, with a token whose scope covers \
                 it. Ask an administrator."
            ),
        ))
    }
}

/// A group of a sign-in provider is changed at the provider: refused for
/// the change of its members.
pub fn require_local_group(group: &Group) -> Result<()> {
    if group.is_local() {
        return Ok(());
    }
    Err(Error::new(
        ErrorCode::RequestInvalid,
        format!(
            "The group `{}` belongs to the sign-in provider `{}`: its name comes from \
             the provider's `group_map` and its members from sign-ins through the \
             provider. Change the group at the provider, or the map in the Hub's \
             configuration.",
            group.name, group.source
        ),
    ))
}

/// Refuses a caller's revision that is not the one of the row just read,
/// before any check of that row: the checks and the write are then of one
/// row. A revision ahead of the row would otherwise be written on once the
/// row reaches it, by a writer the checks did not see.
pub(crate) fn at_revision(stored: i64, read: i64) -> Result<()> {
    if stored == read {
        Ok(())
    } else {
        Err(db(StoreError::Conflict))
    }
}

pub(crate) fn not_found(what: &str) -> Error {
    Error::new(
        ErrorCode::RequestNotFound,
        format!("The {what} does not exist."),
    )
}

impl<S: Store + Clone + 'static> Auth<S> {
    /// Creates an account with a one-time password, which is returned once
    /// and is valid for 24 hours.
    pub async fn create_user(
        &self,
        actor: &Principal,
        name: &str,
        email: Option<&str>,
        role: ServerRole,
    ) -> Result<OneTimePassword> {
        self.check_new_user(actor, name, role).await?;
        let created = self.insert_user(name, email, role).await?;
        self.record(
            self.event_by("user.created", actor)
                .detail(json!({ "user": created.user.name, "role": role.as_str() })),
        );
        Ok(created)
    }

    /// Whether the account's password could be replaced: every refusal of
    /// [`Auth::reset_password`] but that of the revision, and nothing
    /// written.
    pub async fn check_password_reset(&self, actor: &Principal, user: UserId) -> Result<()> {
        require(actor, Perm::ServerUsersManage)?;
        let Some(user) = self.inner.store.user(user).await.map_err(db)? else {
            return Err(not_found("user"));
        };
        self.require_reset_within(actor, &user).await
    }

    /// Whoever replaces a password can sign in as the account: it holds
    /// nothing the actor does not, every space included (AC-45).
    async fn require_reset_within(&self, actor: &Principal, user: &User) -> Result<()> {
        self.require_target_within(
            actor,
            user.id,
            &user.name,
            Act::Identity,
            "user.reset_password",
        )
        .await
    }

    /// Replaces an account's password with a new one-time password, ends
    /// its sessions and revokes its API tokens.
    pub async fn reset_password(
        &self,
        actor: &Principal,
        user: UserId,
        revision: i64,
    ) -> Result<OneTimePassword> {
        require(actor, Perm::ServerUsersManage)?;
        let store = &self.inner.store;
        // One read: what is checked is what is written, on the revision
        // the caller read (or a review noted).
        let Some(mut user) = store.user(user).await.map_err(db)? else {
            return Err(not_found("user"));
        };
        at_revision(user.revision, revision)?;
        self.require_reset_within(actor, &user).await?;
        let now = self.now();
        let (password, hash) = self.new_one_time_password().await?;
        user.password_hash = Some(hash);
        user.must_change_password = true;
        user.otp_expires_at = Some(now + ONE_TIME_PASSWORD_LIFE);
        user.updated_at = now;
        let user = store.update_user(&user).await.map_err(db)?;
        self.revoke_credentials(user.id, None).await?;
        self.record(
            self.event_by("user.password_reset", actor)
                .detail(json!({ "user": user.name })),
        );
        Ok(OneTimePassword {
            expires_at: now + ONE_TIME_PASSWORD_LIFE,
            user,
            password,
        })
    }

    /// Whether an enabled administrator other than `user` exists.
    async fn another_admin_exists(&self, user: UserId) -> Result<bool> {
        let users = self.inner.store.list_users().await.map_err(db)?;
        Ok(users
            .iter()
            .any(|u| u.id != user && u.role == ServerRole::Admin && !u.disabled))
    }

    fn last_admin() -> Error {
        Error::new(
            ErrorCode::RequestInvalid,
            "This is the only administrator who can sign in. Make another user an administrator \
             first.",
        )
    }

    /// DB-37: an administrator cannot disable, demote or delete their own
    /// account, whoever else is an administrator. Compared by user id.
    fn self_lockout() -> Error {
        Error::new(
            ErrorCode::UserSelfLockout,
            "An administrator cannot disable, demote or delete their own account. Ask another \
             administrator to make this change.",
        )
    }

    /// The account as a change would leave it, beside the account as it is
    /// (`was`, the row read), after what refuses the change: the last
    /// administrator who can sign in cannot be demoted or disabled. Nothing
    /// is written.
    async fn changed_user(
        &self,
        actor: &Principal,
        was: User,
        change: &UserChange,
    ) -> Result<(User, User)> {
        let mut user = was.clone();
        let was_admin = was.role == ServerRole::Admin && !was.disabled;
        if let Some(email) = change.email.clone() {
            // An address an administrator sets counts as verified.
            user.email_verified = email.is_some();
            user.email = email;
        }
        if let Some(role) = change.role {
            user.role = role;
        }
        if let Some(disabled) = change.disabled {
            user.disabled = disabled;
        }
        let is_admin = user.role == ServerRole::Admin && !user.disabled;
        if was_admin && !is_admin && actor.user.id == user.id {
            return Err(Self::self_lockout());
        }
        if was_admin && !is_admin && !self.another_admin_exists(user.id).await? {
            return Err(Self::last_admin());
        }
        Ok((was, user))
    }

    /// The account as a change by the actor would leave it, beside the
    /// account as it is, after every refusal of the change but that of the
    /// revision. Nothing is written.
    async fn plan_user_change(
        &self,
        actor: &Principal,
        was: User,
        change: &UserChange,
    ) -> Result<(User, User)> {
        let (was, user) = self.changed_user(actor, was, change).await?;
        // AC-18: the account holds nothing the actor does not, and a new
        // role is one the actor holds.
        self.require_target_within(actor, was.id, &was.name, Act::Other, "user.update")
            .await?;
        if let Some(role) = change.role.filter(|role| *role != was.role) {
            self.require_give_server(actor, role, "user.update", &was.name)?;
            if let Some(key) = role.key() {
                self.require_widen_within(actor, &key, &[was.id], "user.update", &was.name)
                    .await?;
            }
        }
        Ok((was, user))
    }

    /// Whether `change` to the account would be made, short of the write:
    /// every refusal of [`Auth::update_user`] but that of the revision. Used
    /// to refuse a review when it is prepared.
    pub async fn check_user_change(
        &self,
        actor: &Principal,
        user: UserId,
        change: &UserChange,
    ) -> Result<()> {
        require(actor, Perm::ServerUsersManage)?;
        let Some(was) = self.inner.store.user(user).await.map_err(db)? else {
            return Err(not_found("user"));
        };
        self.plan_user_change(actor, was, change).await.map(|_| ())
    }

    /// Whether the actor could create an account of this name with this
    /// role: every refusal of [`Auth::create_user`], and nothing written.
    pub async fn check_new_user(
        &self,
        actor: &Principal,
        name: &str,
        role: ServerRole,
    ) -> Result<()> {
        require(actor, Perm::ServerUsersManage)?;
        self.require_give_server(actor, role, "user.create", name)?;
        check_account_name(name)?;
        if self
            .inner
            .store
            .user_by_name(name)
            .await
            .map_err(db)?
            .is_some()
        {
            return Err(StoreError::NameTaken.into());
        }
        Ok(())
    }

    /// Changes an account's email, role or disabled state, if `revision`
    /// is the stored one. An administrator cannot disable or demote their own
    /// account (`user.self_lockout`), and the last administrator who can sign
    /// in cannot be demoted or disabled.
    pub async fn update_user(
        &self,
        actor: &Principal,
        user: UserId,
        revision: i64,
        change: UserChange,
    ) -> Result<User> {
        let changed = self.update_user_and_note(actor, user, revision, change);
        Ok(changed.await?.0)
    }

    /// As [`Auth::update_user`], with the galaxies that the account was the
    /// last owner of, where the change disables it: they have no owner who
    /// can sign in (GX-15). The change is made all the same; the answer
    /// names those that the actor may open and counts the others.
    pub async fn update_user_and_note(
        &self,
        actor: &Principal,
        user: UserId,
        revision: i64,
        change: UserChange,
    ) -> Result<(User, Ownerless)> {
        require(actor, Perm::ServerUsersManage)?;
        let store = &self.inner.store;
        let Some(was) = store.user(user).await.map_err(db)? else {
            return Err(not_found("user"));
        };
        at_revision(was.revision, revision)?;
        let (was, mut user) = self.plan_user_change(actor, was, &change).await?;
        let was_disabled = was.disabled;
        user.updated_at = self.now();
        // The check above is a first look (it names the refusal early); the
        // write is guarded by the store, where the count and the write are
        // one step, so two administrators who demote each other at once
        // leave one.
        let user = match store.update_user_keeping_an_admin(&user).await {
            Err(openseat_store::repo::StoreError::InUse) => return Err(Self::last_admin()),
            other => other.map_err(db)?,
        };
        // The account is written. An error from here on is answered after
        // the events: a second try would find nothing left to record.
        let (ended, ownerless) = if user.disabled && !was_disabled {
            let ended = self.end_sessions(user.id, None).await;
            (ended, self.left_without_owner(&user).await)
        } else {
            (Ok(()), Vec::new())
        };
        self.inner.cache.invalidate_user(user.id);
        self.record(self.event_by("user.updated", actor).detail(json!({
            "user": user.name,
            "role": user.role.as_str(),
            "role_name": actor.roles.server(&user.role.as_str()).map(|r| &r.name),
            "disabled": user.disabled,
            "email_changed": change.email.is_some(),
        })));
        let ownerless = self.record_ownerless(actor, &user.name, ownerless);
        ended?;
        Ok((user, ownerless))
    }

    /// Deletes an account with its tokens, sessions and memberships, if
    /// `revision` is the stored one. Fails with `conflict.revision` while
    /// a space, deployment, change or run still refers to the account: a
    /// run keeps the account that asked for it for as long as the record
    /// of the run is kept (`runs_kept`). No one deletes their own account
    /// (`user.self_lockout`).
    pub async fn delete_user(&self, actor: &Principal, user: UserId, revision: i64) -> Result<()> {
        let deleted = self.delete_user_and_note(actor, user, revision);
        deleted.await.map(|_| ())
    }

    /// As [`Auth::delete_user`], with the galaxies that lost their last
    /// owner with the account, as [`Auth::update_user_and_note`] answers
    /// them.
    pub async fn delete_user_and_note(
        &self,
        actor: &Principal,
        user: UserId,
        revision: i64,
    ) -> Result<Ownerless> {
        require(actor, Perm::ServerUsersManage)?;
        let store = &self.inner.store;
        let Some(user) = store.user(user).await.map_err(db)? else {
            return Ok(Ownerless::default());
        };
        at_revision(user.revision, revision)?;
        if actor.user.id == user.id {
            return Err(Self::self_lockout());
        }
        self.require_target_within(actor, user.id, &user.name, Act::Other, "user.delete")
            .await?;
        let is_admin = user.role == ServerRole::Admin && !user.disabled;
        if is_admin && !self.another_admin_exists(user.id).await? {
            return Err(Self::last_admin());
        }
        // The check above is a first look (it names the refusal early); the
        // delete is guarded by the store, where the count and the delete
        // are one step, so two administrators who delete each other at once
        // leave one.
        let ownerless = store
            .delete_user_keeping_an_admin(user.id, revision)
            .await
            .map_err(|e| match e {
                StoreError::LastAdministrator => Self::last_admin(),
                StoreError::InUse => Error::new(
                    ErrorCode::ConflictRevision,
                    format!(
                        "The account `{}` cannot be deleted: a space it owns, or a deployment, \
                         a change or a run it asked for, still refers to it. Disable the \
                         account instead (`openseat admin users update {} --disable`); it can \
                         be deleted when those records are gone.",
                        user.name, user.name
                    ),
                ),
                e => db(e),
            })?;
        // Rules that named the user went with it.
        self.inner.cache.invalidate_all();
        self.record(
            self.event_by("user.deleted", actor)
                .detail(json!({ "user": user.name })),
        );
        Ok(self.record_ownerless(actor, &user.name, ownerless))
    }

    /// Refuses a name for a local group that the `group_map` of a
    /// configured provider yields: the provider's group of that name is
    /// created at a sign-in if it does not exist, and a group has one
    /// source.
    pub(crate) fn not_a_provider_group_name(&self, name: &str) -> Result<()> {
        let owner = self
            .inner
            .providers
            .iter()
            .find(|p| p.config.group_map.values().any(|mapped| mapped == name));
        match owner {
            None => Ok(()),
            Some(provider) => Err(Error::new(
                ErrorCode::ConflictNameTaken,
                format!(
                    "The name `{name}` is the name of a group of the sign-in provider `{}`, \
                     by the `group_map` of the Hub's configuration. Choose another name.",
                    provider.id()
                ),
            )),
        }
    }

    /// Whether the actor could create a group of this name with these
    /// members: every refusal of [`Auth::create_group`], and nothing
    /// written.
    pub async fn check_new_group(
        &self,
        actor: &Principal,
        name: &str,
        members: &[UserId],
    ) -> Result<()> {
        require(actor, Perm::ServerGroupsManage)?;
        check_name("group", name)?;
        self.not_a_provider_group_name(name)?;
        // A new group holds no role and is named by no rule, so its members
        // gain nothing by it. They are still held to what adding one later
        // is held to (AC-18): the actor must be able to take them out and
        // to delete the group.
        self.require_new_members(actor, members).await?;
        if self
            .inner
            .store
            .group_by_name(name)
            .await
            .map_err(db)?
            .is_some()
        {
            return Err(StoreError::NameTaken.into());
        }
        Ok(())
    }

    /// Creates a group with the given members.
    pub async fn create_group(
        &self,
        actor: &Principal,
        name: &str,
        members: &[UserId],
    ) -> Result<Group> {
        self.check_new_group(actor, name, members).await?;
        let now = self.now();
        let group = Group {
            id: GroupId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            name: name.to_owned(),
            source: LOCAL_SOURCE.to_owned(),
        };
        // The row and its members in one transaction.
        self.inner
            .store
            .write_group(GroupWrite {
                group: &group,
                create: true,
                members: Some(members),
                role: None,
            })
            .await
            .map_err(db)?;
        self.inner.cache.invalidate_groups();
        self.record(
            self.event_by("group.created", actor)
                .detail(json!({ "group": group.name, "members": members.len() })),
        );
        Ok(group)
    }

    /// Whether the actor could give the group these members: every refusal
    /// of [`Auth::update_group`] for a group that keeps its name but that of
    /// the revision, and nothing written.
    pub async fn check_group_change(
        &self,
        actor: &Principal,
        group: GroupId,
        members: &[UserId],
    ) -> Result<()> {
        require(actor, Perm::ServerGroupsManage)?;
        let Some(group) = self.inner.store.group(group).await.map_err(db)? else {
            return Err(not_found("group"));
        };
        require_local_group(&group)?;
        self.check_member_change(actor, &group, members).await
    }

    /// Renames a group and replaces its members, if `revision` is the
    /// stored one.
    pub async fn update_group(
        &self,
        actor: &Principal,
        group: GroupId,
        revision: i64,
        name: &str,
        members: &[UserId],
    ) -> Result<Group> {
        require(actor, Perm::ServerGroupsManage)?;
        check_name("group", name)?;
        let store = &self.inner.store;
        let Some(mut group) = store.group(group).await.map_err(db)? else {
            return Err(not_found("group"));
        };
        at_revision(group.revision, revision)?;
        require_local_group(&group)?;
        self.check_member_change(actor, &group, members).await?;
        if group.name != name {
            self.not_a_provider_group_name(name)?;
        }
        let now = self.now();
        group.name = name.to_owned();
        group.updated_at = now;
        // The row and its members in one transaction.
        let written = store
            .write_group(GroupWrite {
                group: &group,
                create: false,
                members: Some(members),
                role: None,
            })
            .await
            .map_err(db)?;
        group.revision = written.revision;
        self.inner.cache.invalidate_groups();
        self.record(
            self.event_by("group.updated", actor)
                .detail(json!({ "group": group.name, "members": members.len() })),
        );
        Ok(group)
    }

    /// Whether the actor could delete the group: every refusal of
    /// [`Auth::delete_group`] but that of the revision, and nothing written.
    pub async fn check_group_delete(&self, actor: &Principal, group: GroupId) -> Result<()> {
        require(actor, Perm::ServerGroupsManage)?;
        let Some(group) = self.inner.store.group(group).await.map_err(db)? else {
            return Err(not_found("group"));
        };
        self.require_group_delete(actor, &group).await
    }

    /// Deletes a group with its memberships and the rules that name it, if
    /// `revision` is the stored one.
    pub async fn delete_group(
        &self,
        actor: &Principal,
        group: GroupId,
        revision: i64,
    ) -> Result<()> {
        require(actor, Perm::ServerGroupsManage)?;
        let store = &self.inner.store;
        let Some(group) = store.group(group).await.map_err(db)? else {
            return Ok(());
        };
        at_revision(group.revision, revision)?;
        self.require_group_delete(actor, &group).await?;
        store.delete_group(group.id, revision).await.map_err(db)?;
        self.inner.cache.invalidate_all();
        self.record(
            self.event_by("group.deleted", actor)
                .detail(json!({ "group": group.name })),
        );
        Ok(())
    }

    /// Whether the actor could give the space this visibility and these
    /// rules: every refusal of [`Auth::set_access`] but that of the
    /// revision, and nothing written.
    pub async fn check_access(
        &self,
        actor: &Principal,
        space: SpaceId,
        visibility: Visibility,
        rules: &[(RulePrincipal, SpaceRole)],
        end_bound: &[RulePrincipal],
    ) -> Result<()> {
        let Some(space) = self.inner.store.space(space).await.map_err(db)? else {
            return Err(not_found("space"));
        };
        self.plan_access(actor, &space, None, visibility, rules, end_bound)
            .await
            .map(|_| ())
    }

    /// Whether the actor may give a space that is about to be made the
    /// visibility `to`: what [`Auth::set_access`] asks of a private space
    /// with the owner and the rules of `made`, and refuses, once the actor is
    /// known to manage its access.
    pub fn check_new_visibility(
        &self,
        actor: &Principal,
        name: &openseat_types::id::SpaceName,
        made: &SpaceAccess<'_>,
        to: Visibility,
    ) -> Result<()> {
        if !crate::permissions::visibility_moves_open(Visibility::Private, to) {
            return Ok(());
        }
        let here = actor.giving_in(name, access::space_permissions(&actor.subject(), made));
        self.require_give_space(actor, here, SpaceRole::Viewer, "access.set", name.as_str())
    }

    /// Every refusal of a change of the access of `space`, the row read.
    /// `revision` is compared once the actor is known to manage the access.
    /// Answers the rules of the space that are bound to its galaxy.
    async fn plan_access(
        &self,
        actor: &Principal,
        space: &Space,
        revision: Option<i64>,
        visibility: Visibility,
        rules: &[(RulePrincipal, SpaceRole)],
        end_bound: &[RulePrincipal],
    ) -> Result<Vec<AccessRule>> {
        let store = &self.inner.store;
        let current = store.list_access_rules(space.id).await.map_err(db)?;
        let allowed =
            access::space_permissions(&actor.subject(), &SpaceAccess::of(space, &current))
                .contains(Perm::SpaceAccessManage)
                && actor
                    .grant()
                    .covers(Some(&space.name))
                    .contains(Perm::SpaceAccessManage);
        if !allowed {
            return Err(Error::new(
                ErrorCode::AuthForbidden,
                "Only an owner of the space may change who has access to it.",
            ));
        }
        // DL-4: nothing of a space whose owner this release does not know is
        // changed here.
        if space.owner == Owner::Unknown {
            return Err(db(StoreError::SpaceElsewhere));
        }
        if let Some(revision) = revision {
            at_revision(space.revision, revision)?;
        }
        // A role this release does not know is never written: refuse it
        // before anything is.
        if rules.iter().any(|(_, role)| *role == SpaceRole::Unknown) {
            return Err(Error::new(
                ErrorCode::RoleNotFound,
                "A rule names a role this release does not know.",
            ));
        }
        // AC-18: a rule added or changed gives a role the actor holds in
        // the space, and a rule changed or removed holds none beyond it. A
        // rule bound to the galaxy of the space stays when no rule names its
        // principal and `end_bound` does not (DL-12). When one does, the
        // rule is changed whatever its role: it counts from then on for who
        // is no member of the galaxy too.
        let here = actor.giving_in(
            &space.name,
            access::space_permissions(&actor.subject(), &SpaceAccess::of(space, &current)),
        );
        let name = space.name.to_string();
        for (principal, role) in rules {
            let was = current.iter().find(|r| r.principal == *principal);
            if was.is_none_or(|was| was.role != *role || was.galaxy_bound) {
                self.require_give_space(actor, here, *role, "access.set", &name)?;
            }
        }
        for rule in &current {
            let now = rules.iter().find(|(p, _)| *p == rule.principal);
            let stays = match now {
                Some((_, role)) => *role == rule.role,
                None => rule.galaxy_bound && !end_bound.contains(&rule.principal),
            };
            if !stays {
                self.require_give_space(actor, here, rule.role, "access.set", &name)?;
            }
        }
        // Every account (or everyone) holds the `viewer` role in a space
        // that is open to all users or public: moving a space to or from
        // that is a grant or a removal of it, with the same check.
        if crate::permissions::visibility_moves_open(space.visibility, visibility) {
            self.require_give_space(actor, here, SpaceRole::Viewer, "access.set", &name)?;
        }
        let mut seen = HashSet::new();
        for (principal, _) in rules {
            if !seen.insert(*principal) {
                return Err(Error::new(
                    ErrorCode::RequestInvalid,
                    "A user or group is listed twice. Give each one rule.",
                ));
            }
            let exists = match principal {
                RulePrincipal::User(id) => store.user(*id).await.map_err(db)?.is_some(),
                RulePrincipal::Group(id) => store.group(*id).await.map_err(db)?.is_some(),
            };
            if !exists {
                return Err(Error::new(
                    ErrorCode::RequestInvalid,
                    "A rule names a user or group that does not exist.",
                ));
            }
        }
        Ok(current.into_iter().filter(|r| r.galaxy_bound).collect())
    }

    /// Replaces a space's visibility and rules, if `revision` is the
    /// space's stored one. Only an owner may. Every content session of the
    /// space ends, so that everyone's access is decided again.
    ///
    /// A rule that is bound to the galaxy of the space stays as it is, but
    /// for the principals of `end_bound`, whose bound rule ends, and for
    /// those that `rules` names: theirs is the one named, which is not bound
    /// (DL-12). A principal of `end_bound` without such a rule is passed
    /// over.
    pub async fn set_access(
        &self,
        actor: &Principal,
        space: SpaceId,
        revision: i64,
        visibility: Visibility,
        rules: &[(RulePrincipal, SpaceRole)],
        end_bound: &[RulePrincipal],
    ) -> Result<Space> {
        let store = &self.inner.store;
        let Some(mut space) = store.space(space).await.map_err(db)? else {
            return Err(not_found("space"));
        };
        let bound = self
            .plan_access(actor, &space, Some(revision), visibility, rules, end_bound)
            .await?;
        let now = self.now();
        let rows: Vec<AccessRule> = rules
            .iter()
            .map(|(principal, role)| AccessRule {
                created_at: now,
                space_id: space.id,
                principal: *principal,
                role: *role,
                galaxy_bound: false,
            })
            .collect();
        space.visibility = visibility;
        space.updated_at = now;
        // The space's row, its rules and the end of its content sessions in
        // one transaction: a failure changes none of them.
        let space = store
            .write_access(&space, &rows, end_bound)
            .await
            .map_err(db)?;
        self.inner.cache.invalidate(space.id);
        let named = |rule: &AccessRule| {
            let key = rule.role.as_str();
            let name = actor.roles.space(&key).map(|r| &r.name);
            match rule.principal {
                RulePrincipal::User(id) => {
                    json!({ "user_id": id.to_string(), "role": key, "role_name": name })
                }
                RulePrincipal::Group(id) => {
                    json!({ "group_id": id.to_string(), "role": key, "role_name": name })
                }
            }
        };
        let listed: Vec<_> = rows.iter().map(named).collect();
        let mut detail = json!({
            "visibility": serde_json::to_value(visibility).unwrap_or_default(),
            "rules": listed,
        });
        // Of the rules bound to the galaxy, those that ended, one that
        // became a rule of the list included, and those that stayed.
        let (ended, kept): (Vec<_>, Vec<_>) = bound.iter().partition(|rule| {
            end_bound.contains(&rule.principal)
                || rules.iter().any(|(named, _)| *named == rule.principal)
        });
        for (key, those) in [("end_bound", ended), ("galaxy_bound", kept)] {
            if !those.is_empty() {
                detail[key] = those.into_iter().map(named).collect();
            }
        }
        self.record(
            self.event_by("access.changed", actor)
                .space(space.id)
                .detail(detail),
        );
        Ok(space)
    }
}
