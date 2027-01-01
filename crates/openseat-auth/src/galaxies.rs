//! Acts on galaxies (galaxies design, part A §7): making, changing and
//! deleting one, its bounds and its members, who may move a space in or out,
//! and what an account that is disabled or deleted leaves behind.
//!
//! Every refusal comes before the write. Who may not open a galaxy is told
//! what is told of a galaxy that does not exist.

use crate::access::SpaceAccess;
use crate::admin::{at_revision, not_found, require};
use crate::galaxy_roles::GalaxySets;
use crate::permissions::may_give_space;
use crate::{Auth, Principal, access, db};
use openseat_store::model::{
    AccessRule, Galaxy, GalaxyMember, MemberState, OFFER_LASTS_MS, OfferEnd, Owner, Principal as RulePrincipal,
    RoleRow, Space, SpaceOffer, SpaceRole, User,
};
use openseat_store::repo::{Store, StoreError};
use openseat_types::api::galaxies::PutBounds;
use openseat_types::galaxies::{
    GalaxyBounds, GalaxyName, GalaxySettings, MAX_GALAXY_DESCRIPTION, MAX_GALAXY_MEMBERS,
    MAX_GALAXY_TITLE, MAX_GALAXY_VOLUMES, reserved_prefix,
};
use openseat_types::id::{GalaxyId, GalaxyMemberId, UserId};
use openseat_types::permissions::{Perm, PermSet, RoleKind};
use openseat_types::config::GALAXIES_ENABLED;
use openseat_types::release::GALAXIES_SERIAL;
use openseat_types::{Error, ErrorCode, Result};
use serde_json::{Value, json};

/// An offer that stands, its space, and the rules of the space's access.
pub type StandingOffer = (SpaceOffer, Space, Vec<AccessRule>);

/// A galaxy to make.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewGalaxy {
    pub name: GalaxyName,
    pub title: Option<String>,
    pub description: Option<String>,
    /// The first owner, an enabled account; the actor when absent (GX-6).
    pub owner: Option<UserId>,
}

/// A change of a member of a galaxy, found to be one that the actor may make.
#[derive(Clone, Debug)]
pub struct MemberChange {
    pub galaxy: Galaxy,
    /// The member as it is, if it is one.
    pub before: Option<GalaxyMember>,
    /// The role it gets; `None` where the member is taken out.
    pub role: Option<RoleRow>,
    kind: &'static str,
    name: String,
}

/// The galaxies that an act on an account left without an owner, for the
/// answer to the actor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ownerless {
    /// Those that the actor may open.
    pub named: Vec<(GalaxyId, GalaxyName)>,
    /// How many more there are. The event of each names it.
    pub others: usize,
}

/// The one answer for a galaxy that does not exist and for one the actor may
/// not open.
pub fn galaxy_not_found() -> Error {
    Error::new(
        ErrorCode::GalaxyNotFound,
        "There is no galaxy of this name, or you may not open it.",
    )
}

fn invalid(why: impl Into<String>) -> Error {
    Error::new(ErrorCode::RequestInvalid, why)
}

fn at_limit(why: impl Into<String>) -> Error {
    Error::new(ErrorCode::GalaxyAtLimit, why)
}

fn count(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The title has one line; the description may have several (GX-68).
fn check_texts(title: Option<&str>, description: Option<&str>) -> Result<()> {
    if title.is_some_and(|t| t.chars().count() > MAX_GALAXY_TITLE || t.contains(char::is_control)) {
        return Err(invalid(format!(
            "A title has at most {MAX_GALAXY_TITLE} characters and no control characters."
        )));
    }
    let hidden = |c: char| c.is_control() && !matches!(c, '\n' | '\t');
    if description.is_some_and(|d| d.chars().count() > MAX_GALAXY_DESCRIPTION || d.contains(hidden))
    {
        return Err(invalid(format!(
            "A description has at most {MAX_GALAXY_DESCRIPTION} characters and no control \
             characters but line breaks and tabs."
        )));
    }
    Ok(())
}

/// The detail of an event of the galaxy: its id and name, and `more`.
fn detail(id: GalaxyId, name: &GalaxyName, more: Value) -> Value {
    let mut detail = json!({ "galaxy_id": id.to_string(), "galaxy": name.as_str() });
    if let (Some(all), Value::Object(more)) = (detail.as_object_mut(), more) {
        all.extend(more);
    }
    detail
}

fn bounds_detail(bounds: &GalaxyBounds) -> Value {
    json!({
        "max_spaces": bounds.max_spaces,
        "max_volumes": bounds.max_volumes,
        "volume_quota": bounds.volume_quota,
    })
}

impl<S: Store + Clone + 'static> Auth<S> {
    /// Refuses, with `galaxy.cluster_mixed`, while a live member runs a
    /// release that does not know galaxies (GX-60). Asked where a galaxy is
    /// made, a space is moved in, and a volume is made or mounted.
    pub async fn require_galaxies_everywhere(&self, actor: &Principal) -> Result<()> {
        self.require_serial_everywhere(
            actor,
            GALAXIES_SERIAL,
            "galaxies",
            ErrorCode::GalaxyClusterMixed,
        )
        .await?;
        // A node that starts with galaxies turned off looks for galaxies once
        // it is active. Likeness keeps it out while another node is active,
        // but not beside one that drains and still answers: that one makes
        // none from here on (GX-78). A node records the item only when it is
        // off.
        let members = self.inner.store.members().await.map_err(db)?;
        let off = members.iter().any(|(member, _)| {
            member.ended_at.is_none()
                && matches!(member.state, MemberState::Active | MemberState::Draining)
                && member.fingerprints.contains_key(GALAXIES_ENABLED)
        });
        if off {
            return Err(Error::new(
                ErrorCode::GalaxyClusterMixed,
                "A node of the cluster is set to have no galaxies (`galaxies.enabled`), so none \
                 is changed now. An operator gives every node the same value. Then try again.",
            ));
        }
        Ok(())
    }

    /// Refuses a dashboard token whose person holds more after a fresh
    /// sign-in and has none. The checks of what the actor may give count all
    /// that the account holds, so they are not asked for such a token
    /// (DB-25 (3)). It is asked before anything is read: the refusal is the
    /// same whether the galaxy exists or not.
    fn require_fresh_power(&self, actor: &Principal) -> Result<()> {
        if actor.effective_subject(self.now()).limited {
            return Err(Error::new(
                ErrorCode::AuthRecentSigninRequired,
                "This needs a sign-in within the last 15 minutes. Sign in again, then try again.",
            ));
        }
        Ok(())
    }

    /// The galaxy, for an act that needs `perm` there. An account that may
    /// not open it is told that there is none; a credential whose scope is
    /// too narrow is told so.
    async fn galaxy_to_change(
        &self,
        actor: &Principal,
        id: GalaxyId,
        perm: Perm,
    ) -> Result<Galaxy> {
        self.require_fresh_power(actor)?;
        let galaxy = self.inner.store.galaxy(id).await.map_err(db)?;
        let opens = access::galaxy_permissions(&actor.subject(), id).contains(Perm::GalaxyOpen);
        let Some(galaxy) = galaxy.filter(|_| opens) else {
            return Err(galaxy_not_found());
        };
        if !actor.holds_in_galaxy(id, perm, self.now()) {
            return Err(Error::new(
                ErrorCode::AuthForbidden,
                format!(
                    "You need the permission `{perm}` in the galaxy `{}` to do this, with a \
                     token whose scope covers it. Ask an owner of the galaxy.",
                    galaxy.name
                ),
            ));
        }
        Ok(galaxy)
    }

    /// Makes a galaxy and its first owner (GX-6). The actor is no member
    /// unless it is the owner.
    pub async fn create_galaxy(&self, actor: &Principal, new: NewGalaxy) -> Result<Galaxy> {
        require(actor, Perm::ServerGalaxiesCreate)?;
        self.require_fresh_power(actor)?;
        self.require_galaxies_everywhere(actor).await?;
        let config = &self.inner.config.galaxies;
        let name = new.name;
        if name.is_reserved() || config.reserved_names.iter().any(|n| n == name.as_str()) {
            return Err(invalid(format!(
                "`{name}` is a reserved name; choose another name for the galaxy."
            )));
        }
        check_texts(new.title.as_deref(), new.description.as_deref())?;
        let store = &self.inner.store;
        let no_owner = || invalid("The first owner of the galaxy does not exist or is disabled.");
        let owner = store.user(new.owner.unwrap_or(actor.user.id)).await;
        let owner = owner
            .map_err(db)?
            .filter(|user| !user.disabled)
            .ok_or_else(no_owner)?;
        let now = self.now();
        let bounds = &config.default_bounds;
        let galaxy = Galaxy {
            id: GalaxyId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            name,
            title: new.title.unwrap_or_default(),
            description: new.description.unwrap_or_default(),
            settings: GalaxySettings::default(),
            bounds: GalaxyBounds {
                max_spaces: bounds.max_spaces,
                max_volumes: bounds.max_volumes,
                volume_quota: bounds.volume_quota.as_bytes(),
                ..GalaxyBounds::default()
            },
            control_revision: 1,
        };
        let member = GalaxyMember {
            id: GalaxyMemberId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            galaxy_id: galaxy.id,
            principal: RulePrincipal::User(owner.id),
            role: "owner".to_owned(),
            direct_owner: true,
        };
        store
            .insert_galaxy(&galaxy, &member, config.max)
            .await
            .map_err(|e| match e {
                StoreError::TooMany => at_limit(format!(
                    "The Hub has {}, as many as it may have (`galaxies.max` in its \
                     configuration). Delete a galaxy that is not needed, or raise the limit.",
                    count(config.max.into(), "galaxy", "galaxies")
                )),
                StoreError::NameTaken => Error::new(
                    ErrorCode::ConflictNameTaken,
                    format!(
                        "There is a galaxy `{}` already. Choose another name.",
                        galaxy.name
                    ),
                ),
                StoreError::AddressTaken => Error::new(
                    ErrorCode::ConflictAddressTaken,
                    format!(
                        "The name of a space or an alias begins with `{}`, which would belong \
                         to this galaxy. Choose another name for the galaxy.",
                        reserved_prefix(&galaxy.name)
                    ),
                ),
                StoreError::NotFound => no_owner(),
                e => db(e),
            })?;
        self.inner.cache.invalidate_user(owner.id);
        self.record(self.event_by("galaxy.created", actor).detail(detail(
            galaxy.id,
            &galaxy.name,
            json!({ "title": galaxy.title, "owner": owner.name }),
        )));
        Ok(galaxy)
    }

    /// Changes the title and the description of a galaxy, if `revision` is
    /// its stored one. What is `None` is kept, and so is the name, always.
    pub async fn edit_galaxy(
        &self,
        actor: &Principal,
        id: GalaxyId,
        revision: i64,
        title: Option<String>,
        description: Option<String>,
    ) -> Result<Galaxy> {
        let was = self
            .galaxy_to_change(actor, id, Perm::GalaxySettingsEdit)
            .await?;
        at_revision(was.revision, revision)?;
        check_texts(title.as_deref(), description.as_deref())?;
        let becomes = Galaxy {
            title: title.unwrap_or_else(|| was.title.clone()),
            description: description.unwrap_or_else(|| was.description.clone()),
            updated_at: self.now(),
            ..was.clone()
        };
        let stored = self.write_galaxy(&becomes).await?;
        self.record(self.event_by("galaxy.updated", actor).detail(detail(
            id,
            &stored.name,
            json!({
                "title": { "old": was.title, "new": stored.title },
                "description_changed": was.description != stored.description,
            }),
        )));
        Ok(stored)
    }

    /// Sets the bounds of a galaxy, if `revision` is its stored one (GX-49).
    /// A bound that is absent is kept. One below what the galaxy has refuses
    /// only what would be new.
    pub async fn set_galaxy_bounds(
        &self,
        actor: &Principal,
        id: GalaxyId,
        revision: i64,
        bounds: PutBounds,
    ) -> Result<Galaxy> {
        let (was, mut becomes) = self
            .check_galaxy_bounds(actor, id, Some(revision), bounds)
            .await?;
        becomes.updated_at = self.now();
        let stored = self.write_galaxy(&becomes).await?;
        self.record(self.event_by("galaxy.bounds_changed", actor).detail(detail(
            id,
            &stored.name,
            json!({ "old": bounds_detail(&was.bounds), "new": bounds_detail(&stored.bounds) }),
        )));
        Ok(stored)
    }

    /// The checks of [`Auth::set_galaxy_bounds`], which write nothing: the
    /// galaxy as it is and as it would be. Without `revision` it is asked of
    /// the galaxy as it is now.
    pub async fn check_galaxy_bounds(
        &self,
        actor: &Principal,
        id: GalaxyId,
        revision: Option<i64>,
        bounds: PutBounds,
    ) -> Result<(Galaxy, Galaxy)> {
        // Who holds this opens every galaxy (GX-7).
        require(actor, Perm::ServerGalaxiesManage)?;
        self.require_fresh_power(actor)?;
        let galaxy = self.inner.store.galaxy(id).await.map_err(db)?;
        let was = galaxy.ok_or_else(galaxy_not_found)?;
        if let Some(revision) = revision {
            at_revision(was.revision, revision)?;
        }
        let mut becomes = was.clone();
        let now = &mut becomes.bounds;
        now.max_spaces = bounds.max_spaces.unwrap_or(now.max_spaces);
        now.max_volumes = bounds.max_volumes.unwrap_or(now.max_volumes);
        now.volume_quota = bounds.volume_quota.unwrap_or(now.volume_quota);
        if now.max_volumes > MAX_GALAXY_VOLUMES {
            return Err(invalid(format!(
                "A galaxy has at most {MAX_GALAXY_VOLUMES} volumes: `max_volumes` cannot be \
                 higher."
            )));
        }
        Ok((was, becomes))
    }

    async fn write_galaxy(&self, galaxy: &Galaxy) -> Result<Galaxy> {
        let stored = self.inner.store.update_galaxy(galaxy).await;
        stored.map_err(|e| match e {
            StoreError::NotFound => galaxy_not_found(),
            e => db(e),
        })
    }

    /// Deletes a galaxy that has no space and no volume, with its members,
    /// if `revision` is its stored one.
    pub async fn delete_galaxy(
        &self,
        actor: &Principal,
        id: GalaxyId,
        revision: i64,
    ) -> Result<()> {
        let galaxy = self.galaxy_to_change(actor, id, Perm::GalaxyDelete).await?;
        at_revision(galaxy.revision, revision)?;
        let store = &self.inner.store;
        let held = store.galaxy_counts(id).await.map_err(db)?;
        if held.spaces + held.volumes > 0 {
            return Err(Error::new(
                ErrorCode::GalaxyNotEmpty,
                format!(
                    "The galaxy `{}` still has {} and {}, those that are being removed \
                     included. Delete or move out its spaces and delete its volumes first.",
                    galaxy.name,
                    count(held.spaces, "space", "spaces"),
                    count(held.volumes, "volume", "volumes")
                ),
            ));
        }
        store
            .delete_galaxy(id, revision)
            .await
            .map_err(|e| match e {
                // One was made since the count.
                StoreError::InUse => Error::new(
                    ErrorCode::GalaxyNotEmpty,
                    format!(
                        "The galaxy `{}` has a space or a volume again. Delete or move out its \
                         spaces and delete its volumes first.",
                        galaxy.name
                    ),
                ),
                e => db(e),
            })?;
        self.record(self.event_by("galaxy.deleted", actor).detail(detail(
            id,
            &galaxy.name,
            Value::Null,
        )));
        Ok(())
    }

    /// The member of the galaxy that is this account or group.
    async fn galaxy_member(
        &self,
        galaxy: GalaxyId,
        principal: RulePrincipal,
    ) -> Result<Option<GalaxyMember>> {
        let members = self.inner.store.galaxy_members(galaxy).await.map_err(db)?;
        Ok(members.into_iter().find(|m| m.principal == principal))
    }

    /// What kind of member it is and its name.
    async fn member_name(&self, principal: RulePrincipal) -> Result<(&'static str, String)> {
        let store = &self.inner.store;
        let (kind, name) = match principal {
            RulePrincipal::User(id) => {
                let user = store.user(id).await.map_err(db)?;
                ("user", user.map(|user| user.name))
            }
            RulePrincipal::Group(id) => {
                let group = store.group(id).await.map_err(db)?;
                ("group", group.map(|group| group.name))
            }
        };
        name.map(|name| (kind, name)).ok_or_else(|| not_found(kind))
    }

    async fn galaxy_role_row(&self, name: &str) -> Result<RoleRow> {
        let row = self.inner.store.role_by_name(RoleKind::Galaxy, name).await;
        row.map_err(db)?.ok_or_else(|| {
            Error::new(
                ErrorCode::RoleNotFound,
                format!("There is no galaxy role named `{name}`."),
            )
        })
    }

    /// Makes an account or a group a member of the galaxy with the galaxy
    /// role of this name, or gives a member another role (GX-15). `expected`
    /// is the revision read of the member, 0 for who is none. Answers the
    /// member as stored.
    pub async fn put_galaxy_member(
        &self,
        actor: &Principal,
        galaxy: GalaxyId,
        principal: RulePrincipal,
        role: &str,
        expected: i64,
    ) -> Result<GalaxyMember> {
        self.put_galaxy_member_as(actor, galaxy, principal, (role, None), expected)
            .await
    }

    /// [`Auth::put_galaxy_member`] with the role as somebody was shown it:
    /// its name, and the key and the revision that it had then. When the name
    /// stands for another role, or the role was changed, it is refused with
    /// `conflict.revision` and nothing is written.
    pub async fn put_galaxy_member_as(
        &self,
        actor: &Principal,
        galaxy: GalaxyId,
        principal: RulePrincipal,
        (role, shown): (&str, Option<(&str, i64)>),
        expected: i64,
    ) -> Result<GalaxyMember> {
        let (planned, new) = self
            .plan_member(actor, galaxy, principal, role, Some(expected))
            .await?;
        if shown.is_some_and(|shown| shown != (new.key.as_str(), new.revision)) {
            return Err(role_changed(role));
        }
        let MemberChange {
            galaxy,
            before,
            kind,
            name,
            ..
        } = planned;
        let now = self.now();
        let member = GalaxyMember {
            id: GalaxyMemberId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            galaxy_id: galaxy.id,
            principal,
            role: new.key.clone(),
            // The store says it.
            direct_owner: false,
        };
        let store = &self.inner.store;
        let written = store
            .put_galaxy_member(&member, expected, new.revision)
            .await;
        let stored = match written {
            Ok(stored) => stored,
            Err(e) => {
                return Err(self
                    .why_not_put(e, &galaxy, principal, role, expected)
                    .await);
            }
        };
        if before.as_ref() == Some(&stored) {
            return Ok(stored);
        }
        self.forget_member(principal);
        self.record_member(actor, &galaxy, (kind, &name), before.as_ref(), Some(&new))
            .await;
        Ok(stored)
    }

    /// The checks of a role that an account or a group gets in a galaxy.
    /// Without `expected` they are asked of the member as it is now.
    async fn plan_member(
        &self,
        actor: &Principal,
        galaxy: GalaxyId,
        principal: RulePrincipal,
        role: &str,
        expected: Option<i64>,
    ) -> Result<(MemberChange, RoleRow)> {
        const ACT: &str = "galaxy.member";
        let galaxy = self
            .galaxy_to_change(actor, galaxy, Perm::GalaxyMembersManage)
            .await?;
        let (kind, name) = self.member_name(principal).await?;
        let before = self.galaxy_member(galaxy.id, principal).await?;
        if let Some(expected) = expected
            && before.as_ref().map_or(0, |m| m.revision) != expected
        {
            return Err(member_changed(&name, before.is_some(), expected));
        }
        let new = self.galaxy_role_row(role).await?;
        let Some(gives) = self.galaxy_sets(&new).await? else {
            return Err(crate::galaxy_roles::lost_space_role(role));
        };
        // The actor is held to the role as this node read it. The store
        // writes only on the revision of the row read here, so both must
        // give the same.
        if let Some(known) = actor.roles.galaxy(&new.key)
            && GalaxySets::of(known) != gives
        {
            return Err(role_changed(role));
        }
        if let Some(before) = &before {
            self.require_give_galaxy(actor, galaxy.id, &before.role, ACT, &name)?;
        }
        self.require_give_galaxy(actor, galaxy.id, &new.key, ACT, &name)?;
        let joining = match principal {
            RulePrincipal::User(id) => vec![id],
            RulePrincipal::Group(id) => {
                let members = self.inner.store.list_group_members(id).await;
                members.map_err(db)?.into_iter().map(|u| u.id).collect()
            }
        };
        self.require_wake_rules(actor, galaxy.id, &joining, ACT, &name)
            .await?;
        let planned = MemberChange {
            galaxy,
            before,
            role: Some(new.clone()),
            kind,
            name,
        };
        Ok((planned, new))
    }

    /// The checks of the end of a membership, as [`Auth::plan_member`] makes
    /// them for a role.
    async fn plan_member_end(
        &self,
        actor: &Principal,
        galaxy: GalaxyId,
        principal: RulePrincipal,
        expected: Option<i64>,
    ) -> Result<(MemberChange, GalaxyMember)> {
        let galaxy = self
            .galaxy_to_change(actor, galaxy, Perm::GalaxyMembersManage)
            .await?;
        let (kind, name) = self.member_name(principal).await?;
        let Some(member) = self.galaxy_member(galaxy.id, principal).await? else {
            return Err(no_member(&galaxy, &name));
        };
        if let Some(expected) = expected
            && member.revision != expected
        {
            return Err(member_changed(&name, true, expected));
        }
        self.require_give_galaxy(actor, galaxy.id, &member.role, "galaxy.member", &name)?;
        let planned = MemberChange {
            galaxy,
            before: Some(member.clone()),
            role: None,
            kind,
            name,
        };
        Ok((planned, member))
    }

    /// Whether the actor may give the account or group the galaxy role of
    /// this name, or take it out of the galaxy without one: every refusal of
    /// [`Auth::put_galaxy_member`] and [`Auth::remove_galaxy_member`], those
    /// of the store too. Nothing is written.
    pub async fn check_galaxy_member(
        &self,
        actor: &Principal,
        galaxy: GalaxyId,
        principal: RulePrincipal,
        role: Option<&str>,
    ) -> Result<MemberChange> {
        let planned = match role {
            Some(role) => {
                let planned = self.plan_member(actor, galaxy, principal, role, None);
                planned.await?.0
            }
            None => {
                let planned = self.plan_member_end(actor, galaxy, principal, None);
                planned.await?.0
            }
        };
        let store = &self.inner.store;
        let members = store.galaxy_members(galaxy).await.map_err(db)?;
        if planned.before.is_none() && members.len() >= MAX_GALAXY_MEMBERS as usize {
            return Err(full_of_members(&planned.galaxy));
        }
        let stays = planned.role.as_ref().is_some_and(|new| new.key == "owner");
        if planned.before.as_ref().is_some_and(|m| m.direct_owner) && !stays {
            let mut others = 0;
            let mut enabled = false;
            for owner in members.iter().filter(|m| m.direct_owner) {
                let RulePrincipal::User(id) = owner.principal else {
                    continue;
                };
                let account = store.user(id).await.map_err(db)?;
                if account.is_some_and(|user| !user.disabled) {
                    if owner.principal == principal {
                        enabled = true;
                    } else {
                        others += 1;
                    }
                }
            }
            if enabled && others == 0 {
                return Err(last_owner(&planned.galaxy));
            }
        }
        Ok(planned)
    }

    /// What the store's refusal of a member means: it answers the same for a
    /// galaxy, an account or group and a role, so each is read again.
    async fn why_not_put(
        &self,
        e: StoreError,
        galaxy: &Galaxy,
        principal: RulePrincipal,
        role: &str,
        expected: i64,
    ) -> Error {
        let read = async {
            let name = match self.inner.store.galaxy(galaxy.id).await.map_err(db)? {
                None => return Err(galaxy_not_found()),
                Some(_) => self.member_name(principal).await?.1,
            };
            Ok((name, self.galaxy_member(galaxy.id, principal).await?))
        };
        match e {
            StoreError::LastOwner => last_owner(galaxy),
            StoreError::TooMany => full_of_members(galaxy),
            StoreError::NotFound | StoreError::Conflict => match read.await {
                Err(gone) => gone,
                Ok((name, now)) if now.as_ref().map_or(0, |m| m.revision) != expected => {
                    member_changed(&name, now.is_some(), expected)
                }
                Ok(_) => match self.galaxy_role_row(role).await {
                    Err(gone) => gone,
                    Ok(_) => role_changed(role),
                },
            },
            e => db(e),
        }
    }

    /// Ends the membership of an account or a group. `expected` is the
    /// revision read of the member.
    pub async fn remove_galaxy_member(
        &self,
        actor: &Principal,
        galaxy: GalaxyId,
        principal: RulePrincipal,
        expected: i64,
    ) -> Result<()> {
        let (planned, member) = self
            .plan_member_end(actor, galaxy, principal, Some(expected))
            .await?;
        let MemberChange {
            galaxy, kind, name, ..
        } = planned;
        let store = &self.inner.store;
        let ended = store
            .delete_galaxy_member(galaxy.id, principal, expected, self.now())
            .await;
        match ended {
            Ok(true) => {}
            Ok(false) => return Err(no_member(&galaxy, &name)),
            Err(StoreError::LastOwner) => return Err(last_owner(&galaxy)),
            Err(StoreError::Conflict) => return Err(member_changed(&name, true, expected)),
            Err(e) => return Err(db(e)),
        }
        self.forget_member(principal);
        self.record_member(actor, &galaxy, (kind, &name), Some(&member), None)
            .await;
        Ok(())
    }

    /// What a member held must not be served from the cache.
    fn forget_member(&self, principal: RulePrincipal) {
        match principal {
            RulePrincipal::User(id) => self.inner.cache.invalidate_user(id),
            RulePrincipal::Group(_) => self.inner.cache.invalidate_groups(),
        }
    }

    /// The event of a change of a member, which is written: the name of the
    /// old role is left out where it cannot be read.
    async fn record_member(
        &self,
        actor: &Principal,
        galaxy: &Galaxy,
        (kind, name): (&str, &str),
        old: Option<&GalaxyMember>,
        new: Option<&RoleRow>,
    ) {
        let old_name = match old {
            Some(member) => {
                let row = self.inner.store.role(RoleKind::Galaxy, &member.role).await;
                row.ok().flatten().map(|row| row.name)
            }
            None => None,
        };
        self.record(self.event_by("galaxy.member_changed", actor).detail(detail(
            galaxy.id,
            &galaxy.name,
            json!({
                "kind": kind,
                "name": name,
                "role_old": old.map(|m| json!({ "key": m.role, "name": old_name })),
                "role_new": new.map(|r| json!({ "key": r.key, "name": r.name })),
            }),
        )));
    }

    /// What the actor holds in the space, which is all it may give there
    /// within its scope. An account that may not open the space is told that
    /// there is none.
    async fn held_in_opened(&self, actor: &Principal, space: &Space) -> Result<PermSet> {
        let rules = self.inner.store.list_access_rules(space.id).await;
        let rules = rules.map_err(db)?;
        let held = access::space_permissions(&actor.subject(), &SpaceAccess::of(space, &rules));
        if !held.contains(Perm::SpaceOpen) {
            return Err(not_found("space"));
        }
        Ok(actor.giving_in(&space.name, held))
    }

    /// Whether the actor may move the account's space into the galaxy
    /// (GX-17): `galaxy.spaces.create` there and `space.delete` here. The
    /// owners of the galaxy hold everything in the space from then on, so
    /// the actor holds everything in it too (AC-18): a role that deletes a
    /// space and does no more in it would otherwise become a way to read
    /// and change it.
    ///
    /// The account that owns the space loses it, so the actor is that
    /// account or an administrator, with a token that covers all of it. A
    /// rule that gives another account the role of owner does not make the
    /// space its own to give away.
    ///
    /// The store's move asks what may have changed since: the revision, the
    /// bound of the galaxy, attachments and a deployment that runs.
    pub async fn may_adopt(&self, actor: &Principal, galaxy: &Galaxy, space: &Space) -> Result<()> {
        let galaxy = self
            .galaxy_to_change(actor, galaxy.id, Perm::GalaxySpacesCreate)
            .await?;
        let here = self.held_in_opened(actor, space).await?;
        match space.owner {
            Owner::User(_) => {}
            Owner::Galaxy(_) => {
                return Err(Error::new(
                    ErrorCode::SpaceGalaxyOwned,
                    format!(
                        "The space `{}` belongs to a galaxy already. It is moved out \
                         of it first, by an offer to an account.",
                        space.name
                    ),
                ));
            }
            Owner::Unknown => return Err(db(StoreError::SpaceElsewhere)),
        }
        if !here.contains(Perm::SpaceDelete) {
            return Err(Error::new(
                ErrorCode::AuthForbidden,
                format!(
                    "You need the permission `{}` in the space `{}` to move it into the galaxy \
                     `{}`, with a token whose scope covers it. Ask its owner.",
                    Perm::SpaceDelete,
                    space.name,
                    galaxy.name
                ),
            ));
        }
        self.require_everything(actor, here, "space.move", "move", space)?;
        if !space.owner.is_user(actor.user.id) && !actor.giving_power().admin {
            return Err(Error::new(
                ErrorCode::AuthForbidden,
                format!(
                    "Only the account that owns the space `{}`, or an administrator, moves it \
                     into a galaxy. Ask its owner.",
                    space.name
                ),
            ));
        }
        self.require_galaxies_everywhere(actor).await
    }

    /// Whether the actor may offer the galaxy's space to an account (GX-18):
    /// `galaxy.spaces.transfer` in its galaxy. The account that accepts
    /// holds everything in the space, and may be the actor's own, so the
    /// actor holds everything in it too (AC-18).
    pub async fn may_offer(&self, actor: &Principal, space: &Space) -> Result<()> {
        self.require_fresh_power(actor)?;
        let here = self.held_in_opened(actor, space).await?;
        let galaxy = galaxy_of_space(space)?;
        self.galaxy_to_change(actor, galaxy, Perm::GalaxySpacesTransfer)
            .await?;
        self.require_everything(actor, here, "space.offer", "offer", space)
    }

    /// The actor holds everything in the space that it gives away.
    fn require_everything(
        &self,
        actor: &Principal,
        here: PermSet,
        act: &str,
        verb: &str,
        space: &Space,
    ) -> Result<()> {
        let everything = actor.roles.set_of_rule_role(SpaceRole::Owner);
        may_give_space(here, everything).map_err(|missing| {
            self.denied(
                actor,
                act,
                &space.name.to_string(),
                missing,
                ErrorCode::RoleNotHeld,
                format!(
                    "You cannot {verb} the space `{}`: whoever gets it holds everything in it, \
                     so you need every permission there, with a token whose scope covers it. You \
                     do not hold {missing}. Ask an owner of the space.",
                    space.name
                ),
            )
        })
    }

    /// Whether the maker of an offer may still make it: the account exists
    /// and is enabled, holds `galaxy.spaces.transfer` in the galaxy that owns
    /// the space now, and holds everything in the space. It is read afresh:
    /// nobody accepts an offer while its maker lacks the power it was made
    /// with.
    ///
    /// Such an offer sleeps and is not ended by this: it is as if there were
    /// none, and it is valid again, within its seven days, when its maker has
    /// the power again. The removal of the maker from the galaxy ends it, and
    /// so do its withdrawal, its time and a new offer of the space.
    ///
    /// The answer is the rules of the space's access, which were read for it;
    /// `None` where the offer does not stand.
    async fn offer_stands(
        &self,
        offer: &SpaceOffer,
        space: &Space,
    ) -> Result<Option<Vec<AccessRule>>> {
        let Owner::Galaxy(galaxy) = space.owner else {
            return Ok(None);
        };
        let store = &self.inner.store;
        let maker = store.user(offer.by_user).await.map_err(db)?;
        let Some(maker) = maker.filter(|maker| !maker.disabled) else {
            return Ok(None);
        };
        let maker = crate::subject_of(store, &maker, self.roles()?).await?;
        if !access::galaxy_permissions(&maker, galaxy).contains(Perm::GalaxySpacesTransfer) {
            return Ok(None);
        }
        let rules = store.list_access_rules(space.id).await.map_err(db)?;
        let held = access::space_permissions(&maker, &SpaceAccess::of(space, &rules));
        let everything = maker.roles.set_of_rule_role(SpaceRole::Owner);
        let stands = offer.space_id == space.id && may_give_space(held, everything).is_ok();
        Ok(stands.then_some(rules))
    }

    /// Whether the actor may accept the offer of `space`, the row read
    /// (GX-18): it is made to the actor's account, its maker may still make
    /// it, the account may own a space, by this credential too, and it is
    /// not past its time. To everybody else, and for an offer whose maker
    /// may not make it any more, the answer is the same as without an offer.
    ///
    /// The store's move reads the offer again: it may be withdrawn, or be
    /// past its time, between this and the write. It is given the revision
    /// of `space`, so that the galaxy is the one asked about here.
    pub async fn may_accept(
        &self,
        actor: &Principal,
        offer: &SpaceOffer,
        space: &Space,
    ) -> Result<()> {
        if offer.to_user != actor.user.id || self.offer_stands(offer, space).await?.is_none() {
            return Err(no_offer());
        }
        require(actor, Perm::ServerSpacesCreate)?;
        if offer.expires_at <= self.now() {
            return Err(db(StoreError::Expired));
        }
        Ok(())
    }

    /// The offer of the space to the actor's account whose maker may still
    /// make it, past its time or not.
    pub async fn offer_to(&self, actor: &Principal, space: &Space) -> Result<Option<SpaceOffer>> {
        let offer = self.inner.store.offer(space.id).await.map_err(db)?;
        Ok(match offer {
            Some(offer)
                if offer.to_user == actor.user.id
                    && self.offer_stands(&offer, space).await?.is_some() =>
            {
                Some(offer)
            }
            _ => None,
        })
    }

    /// The offers to the actor's account that are live and whose maker may
    /// still make them, the oldest first, each with its space.
    pub async fn offers_to(&self, actor: &Principal) -> Result<Vec<(SpaceOffer, Space)>> {
        let to = self.inner.store.offers_to(actor.user.id, self.now()).await;
        let standing = self.standing(to.map_err(db)?).await?;
        Ok(standing
            .into_iter()
            .map(|(offer, space, _)| (offer, space))
            .collect())
    }

    /// The offers of the galaxy's spaces that are live and whose maker may
    /// still make them, the oldest first, each with its space and the rules of
    /// its access. Who may read them is the caller's to ask.
    pub async fn offers_in(&self, galaxy: GalaxyId) -> Result<Vec<StandingOffer>> {
        let made = self.inner.store.offers_in(galaxy, self.now()).await;
        self.standing(made.map_err(db)?).await
    }

    async fn standing(&self, offers: Vec<SpaceOffer>) -> Result<Vec<StandingOffer>> {
        let store = &self.inner.store;
        let mut standing = Vec::new();
        for offer in offers {
            let space = store.space(offer.space_id).await.map_err(db)?;
            if let Some(space) = space
                && let Some(rules) = self.offer_stands(&offer, &space).await?
            {
                standing.push((offer, space, rules));
            }
        }
        Ok(standing)
    }

    /// Offers the galaxy's space, the row read, to an account for seven days
    /// (GX-18, [`Auth::may_offer`]). A space has one offer: a live one is
    /// withdrawn first. One that is past its time, or whose maker may not
    /// make it any more, does not stand in the way.
    pub async fn offer_space(
        &self,
        actor: &Principal,
        space: &Space,
        to: &User,
    ) -> Result<SpaceOffer> {
        let there = self.check_offer(actor, space).await?;
        let store = &self.inner.store;
        let now = self.now();
        let galaxy = space.owner.galaxy();
        if let Some((there, why)) = there {
            let ended = store.delete_offer(space.id, Some(&there)).await;
            if ended.map_err(db)?.is_some() {
                self.record_offer(actor, &there, galaxy, Some(why));
            }
        }
        let offer = SpaceOffer {
            space_id: space.id,
            created_at: now,
            updated_at: now,
            revision: 1,
            to_user: to.id,
            by_user: actor.user.id,
            expires_at: now + OFFER_LASTS_MS,
        };
        store.put_offer(&offer).await.map_err(|e| match e {
            // The space left the galaxy, or another offer was made meanwhile.
            StoreError::Conflict => offered_already(space),
            StoreError::NotFound => not_found("user or space"),
            e => db(e),
        })?;
        self.record_offer(actor, &offer, galaxy, None);
        Ok(offer)
    }

    /// Whether the actor may offer the galaxy's space now, which nothing is
    /// written for: [`Auth::may_offer`], and no live offer of it is in the
    /// way. Answers one that is not and that a new one ends, with why.
    pub async fn check_offer(
        &self,
        actor: &Principal,
        space: &Space,
    ) -> Result<Option<(SpaceOffer, OfferEnd)>> {
        self.may_offer(actor, space).await?;
        let there = self.inner.store.offer(space.id).await.map_err(db)?;
        let Some(there) = there else {
            return Ok(None);
        };
        let why = if there.expires_at <= self.now() {
            OfferEnd::Expired
        } else if self.offer_stands(&there, space).await?.is_some() {
            return Err(offered_already(space));
        } else {
            OfferEnd::MakerMayNot
        };
        Ok(Some((there, why)))
    }

    /// Withdraws the offer of the galaxy's space, whoever made it: whoever
    /// may offer the galaxy's spaces may.
    pub async fn withdraw_offer(&self, actor: &Principal, space: &Space) -> Result<()> {
        self.held_in_opened(actor, space).await?;
        let galaxy = galaxy_of_space(space)?;
        self.galaxy_to_change(actor, galaxy, Perm::GalaxySpacesTransfer)
            .await?;
        self.end_offer(actor, space, None, OfferEnd::Withdrawn)
            .await?
            .ok_or_else(|| {
                Error::new(
                    ErrorCode::OfferNotFound,
                    format!("The space `{}` is offered to nobody.", space.name),
                )
            })
    }

    /// Declines an offer of the space to the actor's account
    /// ([`Auth::may_accept`]).
    pub async fn decline_offer(
        &self,
        actor: &Principal,
        offer: &SpaceOffer,
        space: &Space,
    ) -> Result<()> {
        self.may_accept(actor, offer, space).await?;
        self.end_offer(actor, space, Some(offer), OfferEnd::Declined)
            .await?
            .ok_or_else(no_offer)
    }

    async fn end_offer(
        &self,
        actor: &Principal,
        space: &Space,
        read: Option<&SpaceOffer>,
        why: OfferEnd,
    ) -> Result<Option<()>> {
        let ended = self.inner.store.delete_offer(space.id, read).await;
        let Some(ended) = ended.map_err(db)? else {
            return Ok(None);
        };
        self.record_offer(actor, &ended, space.owner.galaxy(), Some(why));
        Ok(Some(()))
    }

    fn record_offer(
        &self,
        actor: &Principal,
        offer: &SpaceOffer,
        galaxy: Option<GalaxyId>,
        ended: Option<OfferEnd>,
    ) {
        let event = offer.event(galaxy, ended, self.now());
        self.record(event.actor(actor.user.id, actor.source_addr));
    }

    /// The galaxies that have no owner now that this account, an owner of
    /// its own, is disabled (GX-15). It is read after the write, which
    /// stands: where it cannot be read, that is logged, and `ownerless_galaxies`
    /// names the galaxies at any later read.
    pub(crate) async fn left_without_owner(&self, user: &User) -> Vec<(GalaxyId, GalaxyName)> {
        let read = async {
            let store = &self.inner.store;
            let mut left = Vec::new();
            for (id, name) in store.ownerless_galaxies().await? {
                let members = store.galaxy_members(id).await?;
                let owned = members
                    .iter()
                    .any(|m| m.direct_owner && m.principal == RulePrincipal::User(user.id));
                if owned {
                    left.push((id, name));
                }
            }
            Ok::<_, StoreError>(left)
        };
        read.await.unwrap_or_else(|e| {
            tracing::warn!("the galaxies without an owner could not be read: {e}");
            Vec::new()
        })
    }

    /// Records that the galaxies lost their last owner with this account.
    /// The answer names to the actor those that the credential may open.
    pub(crate) fn record_ownerless(
        &self,
        actor: &Principal,
        user: &str,
        galaxies: Vec<(GalaxyId, GalaxyName)>,
    ) -> Ownerless {
        for (id, name) in &galaxies {
            let event = self.event_by("galaxy.ownerless", actor);
            self.record(event.detail(detail(*id, name, json!({ "user": user }))));
        }
        let all = galaxies.len();
        let mut named = galaxies;
        named.retain(|(id, _)| actor.holds_in_galaxy(*id, Perm::GalaxyOpen, self.now()));
        Ownerless {
            others: all - named.len(),
            named,
        }
    }
}

/// The galaxy that owns the space.
fn galaxy_of_space(space: &Space) -> Result<GalaxyId> {
    match space.owner {
        Owner::Galaxy(galaxy) => Ok(galaxy),
        Owner::User(_) => Err(Error::new(
            ErrorCode::GalaxySpaceNotIn,
            format!("The space `{}` belongs to no galaxy.", space.name),
        )),
        Owner::Unknown => Err(db(StoreError::SpaceElsewhere)),
    }
}

/// The answer to every account that no live offer of a space names, whether
/// there is such a space, or an offer of it to another, or not.
pub fn no_offer() -> Error {
    Error::new(
        ErrorCode::OfferNotFound,
        "There is no offer of this space to you.",
    )
}

fn offered_already(space: &Space) -> Error {
    Error::new(
        ErrorCode::ConflictRevision,
        format!(
            "The space `{}` is offered to an account already, or left the galaxy. Look at it \
             again, and withdraw the offer before you make another.",
            space.name
        ),
    )
}

fn full_of_members(galaxy: &Galaxy) -> Error {
    at_limit(format!(
        "The galaxy `{}` has {MAX_GALAXY_MEMBERS} members, as many as a galaxy may have. Remove \
         one, or make a group a member.",
        galaxy.name
    ))
}

fn last_owner(galaxy: &Galaxy) -> Error {
    Error::new(
        ErrorCode::GalaxyLastOwner,
        format!(
            "This is the last account that is an owner of the galaxy `{}` itself, not through a \
             group, and can sign in. Make another account an owner first.",
            galaxy.name
        ),
    )
}

fn no_member(galaxy: &Galaxy, name: &str) -> Error {
    Error::new(
        ErrorCode::RequestNotFound,
        format!("`{name}` is not a member of the galaxy `{}`.", galaxy.name),
    )
}

fn role_changed(role: &str) -> Error {
    Error::new(
        ErrorCode::ConflictRevision,
        format!("The galaxy role `{role}` was changed a moment ago. Try again in a few seconds."),
    )
}

/// The member is not as the caller read it.
fn member_changed(name: &str, is_member: bool, expected: i64) -> Error {
    let why = match (is_member, expected) {
        (true, 0) => "is a member of the galaxy already",
        (true, _) => "was changed as a member since you read it",
        (false, _) => "is no longer a member of the galaxy",
    };
    Error::new(
        ErrorCode::ConflictRevision,
        format!("`{name}` {why}. Read the members again and retry."),
    )
}
