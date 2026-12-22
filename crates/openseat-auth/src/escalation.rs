//! No account gives more than it holds (AC-18), and the administrators stay
//! (AC-19): what an act on another account, a group or a rule checks beyond
//! the permission that opens it.

use crate::access::{self, SpaceAccess, Subject};
use crate::admin::not_found;
use crate::permissions::{Act, Holdings, Missing, may_give_server, may_give_space, target_within};
use crate::{Auth, Principal, db};
use openseat_store::model::{Group, Millis, ServerRole, SpaceRole};
use openseat_store::repo::Store;
use openseat_types::id::{GroupId, SpaceId, UserId};
use openseat_types::permissions::PermSet;
use openseat_types::{Error, ErrorCode, Result};
use serde_json::json;
use std::collections::BTreeMap;

/// One `role.denied` event a minute for each actor.
const DENIED_WINDOW: Millis = 60_000;

impl<S: Store + Clone + 'static> Auth<S> {
    /// What the account holds: its power, and its permissions in each space
    /// where it holds any.
    pub async fn holdings(&self, user: UserId) -> Result<Holdings> {
        let store = &self.inner.store;
        let Some(user) = store.user(user).await.map_err(db)? else {
            return Err(not_found("user"));
        };
        let groups = store
            .list_groups_of_user(user.id)
            .await
            .map_err(db)?
            .into_iter()
            .map(|g| g.id)
            .collect();
        let subject = Subject::new(user.id, user.role, groups, self.roles()?);
        self.holdings_of(&subject).await
    }

    pub(crate) async fn holdings_of(&self, subject: &Subject) -> Result<Holdings> {
        let store = &self.inner.store;
        let rules = store
            .list_access_rules_of_user(subject.user_id)
            .await
            .map_err(db)?;
        let mut spaces: BTreeMap<SpaceId, PermSet> = BTreeMap::new();
        for space in store.list_spaces().await.map_err(db)? {
            let mine: Vec<_> = rules
                .iter()
                .filter(|r| r.space_id == space.id)
                .cloned()
                .collect();
            let held = access::space_permissions(subject, &SpaceAccess::of(&space, &mine));
            if !held.is_empty() {
                spaces.insert(space.id, held);
            }
        }
        Ok(Holdings {
            power: access::power(subject),
            spaces,
        })
    }

    /// Records the refusal (one event a minute for each actor) and answers
    /// it.
    fn denied(
        &self,
        actor: &Principal,
        act: &str,
        target: &str,
        missing: Option<Missing>,
        code: ErrorCode,
        message: String,
    ) -> Error {
        let allowed =
            self.inner
                .denied_events
                .note(&actor.user.id.to_string(), self.now(), DENIED_WINDOW, 1);
        if allowed.record {
            self.record(self.event_by("role.denied", actor).detail(json!({
                "act": act,
                "target": target,
                "missing": missing.map(|m| m.to_string()).unwrap_or_default(),
            })));
        }
        Error::new(code, message)
    }

    /// The actor holds what the server role `role` holds (AC-18).
    pub(crate) fn require_give_server(
        &self,
        actor: &Principal,
        role: ServerRole,
        act: &str,
        target: &str,
    ) -> Result<()> {
        let snapshot = &actor.roles;
        let entry = role
            .key()
            .and_then(|key| snapshot.server(&key))
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::RoleNotFound,
                    "There is no server role of this name.",
                )
            })?;
        may_give_server(&access::power(&actor.subject()), entry).map_err(|missing| {
            self.denied(
                actor,
                act,
                target,
                Some(missing),
                ErrorCode::RoleNotHeld,
                format!(
                    "You cannot give `{}`: it holds {missing}, which you do not hold here. Ask \
                     an administrator.",
                    entry.name
                ),
            )
        })
    }

    /// The actor holds what the space role `role` holds in the space.
    pub(crate) fn require_give_space(
        &self,
        actor: &Principal,
        here: PermSet,
        role: SpaceRole,
        act: &str,
        target: &str,
    ) -> Result<()> {
        let snapshot = &actor.roles;
        let set = snapshot.set_of_rule_role(role);
        may_give_space(here, set).map_err(|missing| {
            self.denied(
                actor,
                act,
                target,
                Some(missing),
                ErrorCode::RoleNotHeld,
                format!(
                    "You cannot give `{}`: it holds {missing}, which you do not hold here. Ask \
                     an owner of the space.",
                    role.key()
                        .and_then(|k| snapshot.space(&k).map(|e| e.name.clone()))
                        .unwrap_or_else(|| role.as_str().into_owned())
                ),
            )
        })
    }

    /// The target holds nothing the actor does not (AC-18, AC-45).
    pub(crate) async fn require_target_within(
        &self,
        actor: &Principal,
        target: UserId,
        name: &str,
        act: Act,
        what: &str,
    ) -> Result<()> {
        let mine = self.holdings_of(&actor.subject()).await?;
        let theirs = self.holdings(target).await?;
        if target_within(&mine, &theirs, act) {
            return Ok(());
        }
        Err(self.denied(
            actor,
            what,
            name,
            None,
            ErrorCode::RoleTargetExceeds,
            format!("`{name}` holds more than you do, so only an administrator can do this."),
        ))
    }

    /// Whether the account would still hold `admin` with `group` taken
    /// away from what it holds (it leaves the group, or the group's role is
    /// not `admin` any more).
    pub(crate) fn admin_without(&self, actor: &Principal, group: GroupId) -> bool {
        let groups: Vec<GroupId> = actor
            .groups
            .iter()
            .map(|g| g.id)
            .filter(|g| *g != group)
            .collect();
        access::power(&Subject::new(
            actor.user.id,
            actor.role,
            groups,
            std::sync::Arc::clone(&actor.roles),
        ))
        .admin
    }

    /// DB-37 extended: an account that holds `admin` is not made to leave it
    /// by its own act (its own role, leaving a group, a group's role).
    pub(crate) fn lockout_error() -> Error {
        Error::new(
            ErrorCode::UserSelfLockout,
            "An administrator cannot disable, demote or delete their own account. Ask another \
             administrator to make this change.",
        )
    }

    /// A change of a group's members (AC-18, AC-50, DB-37): each member
    /// added or removed holds nothing the actor does not, the actor may give
    /// the group's role and the set of each rule that names the group in
    /// its space, and an administrator does not leave `admin` by leaving a
    /// group that gives it.
    pub(crate) async fn check_member_change(
        &self,
        actor: &Principal,
        group: &Group,
        members: &[UserId],
    ) -> Result<()> {
        let store = &self.inner.store;
        let now: Vec<UserId> = store
            .list_group_members(group.id)
            .await
            .map_err(db)?
            .into_iter()
            .map(|u| u.id)
            .collect();
        let changed: Vec<(UserId, String)> = {
            let mut changed = Vec::new();
            for id in members.iter().filter(|id| !now.contains(id)) {
                if let Some(user) = store.user(*id).await.map_err(db)? {
                    changed.push((user.id, user.name));
                }
            }
            for user in store.list_group_members(group.id).await.map_err(db)? {
                if !members.contains(&user.id) {
                    changed.push((user.id, user.name));
                }
            }
            changed
        };
        if changed.is_empty() {
            return Ok(());
        }
        // DB-37: leaving a group that gives `admin`, without `admin` of
        // one's own.
        if changed.iter().any(|(id, _)| *id == actor.user.id)
            && crate::access::holds_admin(&actor.subject())
            && !self.admin_without(actor, group.id)
        {
            return Err(Self::lockout_error());
        }
        let held = store
            .group_server_roles()
            .await
            .map_err(db)?
            .into_iter()
            .find(|(id, _)| *id == group.id)
            .map(|(_, key)| key);
        if let Some(role) = held.as_deref().and_then(ServerRole::parse) {
            self.require_give_server(actor, role, "group.members", &group.name)?;
        }
        // The rules that name the group, in their spaces.
        let mine = self.holdings_of(&actor.subject()).await?;
        for space in store.list_spaces().await.map_err(db)? {
            for rule in store.list_access_rules(space.id).await.map_err(db)? {
                if rule.principal == openseat_store::model::Principal::Group(group.id) {
                    let here = mine
                        .spaces
                        .get(&space.id)
                        .copied()
                        .unwrap_or(PermSet::EMPTY);
                    self.require_give_space(actor, here, rule.role, "group.members", &group.name)?;
                }
            }
        }
        for (id, name) in &changed {
            self.require_target_within(actor, *id, name, Act::Other, "group.members")
                .await?;
        }
        Ok(())
    }

    /// Gives a group a server role by name, or none, if `revision` is the
    /// group's stored one (AC-16, AC-18, AC-27).
    pub async fn set_group_role(
        &self,
        actor: &Principal,
        group: GroupId,
        revision: i64,
        role: Option<&str>,
    ) -> Result<Group> {
        crate::admin::require(actor, openseat_types::permissions::Perm::ServerGroupsManage)?;
        self.require_roles_readable_everywhere().await?;
        let store = &self.inner.store;
        let Some(stored) = store.group(group).await.map_err(db)? else {
            return Err(not_found("group"));
        };
        let held = store
            .group_server_roles()
            .await
            .map_err(db)?
            .into_iter()
            .find(|(id, _)| *id == group)
            .map(|(_, key)| key);
        // The role now held, and the role asked for, each by what the actor
        // may give: neither goes beyond what the actor holds.
        let target = stored.name.clone();
        if let Some(key) = &held {
            if let Some(role) = ServerRole::parse(key) {
                self.require_give_server(actor, role, "group.role", &target)?;
            } else {
                return Err(Error::new(
                    ErrorCode::RoleInvalid,
                    "The group holds a role this release does not know; it is not changed here.",
                ));
            }
        }
        let new = match role {
            None => None,
            Some(name) => {
                let Some(row) = store
                    .role_by_name(openseat_types::permissions::RoleKind::Server, name)
                    .await
                    .map_err(db)?
                else {
                    return Err(Error::new(
                        ErrorCode::RoleNotFound,
                        format!("There is no server role named `{name}`."),
                    ));
                };
                if row.key == "admin" && !self.inner.config.groups_may_hold_admin {
                    return Err(Error::new(
                        ErrorCode::RoleInvalid,
                        "A group holds `admin` only while the Hub's configuration sets \
                         `auth.groups_may_hold_admin`; the role `admin` has the key `admin`.",
                    ));
                }
                let parsed = ServerRole::parse(&row.key).ok_or_else(|| {
                    Error::new(
                        ErrorCode::RoleInvalid,
                        "The role cannot be given to a group.",
                    )
                })?;
                self.require_give_server(actor, parsed, "group.role", &target)?;
                Some(row)
            }
        };
        // DB-37: nobody makes themselves lose `admin` through a group.
        let loses = held.as_deref() == Some("admin")
            && new.as_ref().is_none_or(|row| row.key != "admin")
            && actor.groups.iter().any(|g| g.id == group)
            && crate::access::holds_admin(&actor.subject())
            && !self.admin_without(actor, group);
        if loses {
            return Err(Self::lockout_error());
        }
        let written = store
            .set_group_server_role(
                group,
                revision,
                new.as_ref().map(|row| (row.key.as_str(), row.revision)),
                self.now(),
            )
            .await
            .map_err(|e| match e {
                openseat_store::repo::StoreError::InUse => Error::new(
                    ErrorCode::ConflictRevision,
                    "The role or the group was changed meanwhile. Read it again and retry.",
                ),
                e => db(e),
            })?;
        self.roles_changed(written.access_revision).await?;
        self.inner.cache.invalidate_groups();
        let old_name = match &held {
            Some(key) => store
                .role(openseat_types::permissions::RoleKind::Server, key)
                .await
                .map_err(db)?
                .map(|r| r.name),
            None => None,
        };
        self.record(self.event_by("group.role_changed", actor).detail(json!({
            "group": stored.name,
            "role_old": { "key": held, "name": old_name },
            "role_new": {
                "key": new.as_ref().map(|r| r.key.clone()),
                "name": new.as_ref().map(|r| r.name.clone()),
            },
        })));
        let mut group = stored;
        group.revision = written.revision;
        Ok(group)
    }
}
