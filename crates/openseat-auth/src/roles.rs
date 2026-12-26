//! Creating, editing and deleting roles (design `roles.md`, §4 and §10).
//!
//! Only an account that holds `server.roles.manage`, and a credential whose
//! scope covers it, changes a role. Each change is checked here and then
//! written by the store in one transaction; the snapshot of this node is
//! swapped before the call returns, and the other nodes read the new
//! access revision at their next poll.

use crate::admin::{not_found, require};
use crate::galaxy_roles::changes;
use crate::permissions::Missing;
use crate::token::token_detail;
use crate::{Auth, Principal, db};
use openseat_store::model::Token;
use openseat_store::model::{
    MAX_ROLES_PER_KIND, MemberState, RolePerms, RoleRow, RoleUse, ServerRole,
};
use openseat_store::repo::{Store, StoreError};
use openseat_types::api::roles::{MAX_LISTED_TOKENS, RoleFollower};
use openseat_types::api::roles::{MAX_ROLE_DESCRIPTION, check_role_name};
use openseat_types::id::UserId;
use openseat_types::permissions::{Class, Kind, Perm, PermSet, RoleKind};
use openseat_types::release::{GALAXIES_SERIAL, PREBUILT_KINDS_SERIAL, ROLES_SERIAL};
use openseat_types::{Error, ErrorCode, Result};
use serde_json::json;
use std::collections::HashMap;

/// A role to make. Names, not keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewRole {
    pub kind: RoleKind,
    pub name: String,
    pub description: String,
    pub permissions: Vec<String>,
    /// A server role's reach: a space role's name, or `*`. The space role
    /// `viewer` when absent.
    pub reach: Option<String>,
    pub every_space: Option<String>,
}

/// A partial change to a role: a field that is `None` is kept.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoleChange {
    pub name: Option<String>,
    pub description: Option<String>,
    pub permissions: Option<Vec<String>>,
    pub reach: Option<String>,
    /// `Some(None)` clears the every-space role.
    pub every_space: Option<Option<String>>,
}

/// A role as a change would leave it, beside the role as it is. Nothing of
/// it is written: the revision and the time are those of the role.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedChange {
    pub was: RoleRow,
    pub becomes: RoleRow,
}

/// A role a delete would take away, what holds it now, and the role that
/// would take its place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedDelete {
    pub role: RoleRow,
    pub held: RoleUse,
    pub replacement: Option<RoleRow>,
}

/// What a delete moved to the replacement, and the tokens it revoked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Moved {
    pub users: u64,
    pub groups: u64,
    pub rules: u64,
    /// Members of galaxies, for a galaxy role.
    pub members: u64,
    /// At most [`MAX_LISTED_TOKENS`] of the revoked tokens.
    pub revoked: Vec<RoleFollower>,
    pub revoked_count: u64,
}

pub(crate) fn invalid(why: impl Into<String>) -> Error {
    Error::new(ErrorCode::RoleInvalid, why)
}

/// What makes and changes a galaxy role is in [`crate::galaxy_roles`], by
/// rules of its own. The functions here refuse one by name, so that none is
/// taken for a server role. GX1: B6 sends the requests there.
fn no_galaxy_role() -> Error {
    invalid(
        "This release cannot make or change a galaxy role yet. Use a role of the kind `server` \
         or `space`.",
    )
}

fn kind_text(kind: RoleKind) -> &'static str {
    match kind {
        RoleKind::Server => "server",
        RoleKind::Space => "space",
        RoleKind::Galaxy => "galaxy",
    }
}

fn plural(count: u64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// The permissions of a role, as sorted names.
pub(crate) fn names(set: PermSet) -> Vec<&'static str> {
    set.names()
}

/// What a role holds and gives, as sets.
#[derive(Clone, Copy, Debug, Default)]
struct RoleSets {
    permissions: PermSet,
    reach: PermSet,
    every_space: PermSet,
}

impl RoleSets {
    fn without(self, before: RoleSets) -> RoleSets {
        RoleSets {
            permissions: self.permissions.difference(before.permissions),
            reach: self.reach.difference(before.reach),
            every_space: self.every_space.difference(before.every_space),
        }
    }
}

/// The permissions a role of `kind` may hold: the kind's own.
fn own_kind(kind: RoleKind) -> Kind {
    match kind {
        RoleKind::Server => Kind::Server,
        RoleKind::Space => Kind::Space,
        RoleKind::Galaxy => Kind::Galaxy,
    }
}

/// The permissions that a release of serial 1 does not know, with the first
/// serial that does (AC-48). Such a release would drop the name from a role
/// it reads, and refuse a whole token whose entry names it.
const NEWER: [(Perm, u32); 3] = [
    (Perm::SpaceDeployBinary, PREBUILT_KINDS_SERIAL),
    (Perm::ServerGalaxiesCreate, GALAXIES_SERIAL),
    (Perm::ServerGalaxiesManage, GALAXIES_SERIAL),
];

/// The checks of a role's name and description, where they are given.
pub(crate) fn check_role_texts(name: Option<&str>, description: Option<&str>) -> Result<()> {
    if let Some(name) = name {
        check_role_name(name).map_err(|why| invalid(format!("`{name}`: {why}.")))?;
    }
    if description.is_some_and(|text| text.chars().count() > MAX_ROLE_DESCRIPTION) {
        return Err(invalid(format!(
            "A description has at most {MAX_ROLE_DESCRIPTION} characters."
        )));
    }
    Ok(())
}

/// Checks 5 of the order: each name is a permission of this release, of the
/// kind of the role, and not reserved.
pub(crate) fn parse_permissions(kind: RoleKind, given: &[String]) -> Result<PermSet> {
    let mut set = PermSet::EMPTY;
    for name in given {
        let Ok(perm) = name.parse::<Perm>() else {
            return Err(Error::new(
                ErrorCode::RolePermissionUnknown,
                format!(
                    "`{name}` is not a permission. `openseat admin roles permissions` lists them."
                ),
            ));
        };
        if perm.kind() != own_kind(kind) {
            return Err(invalid(format!(
                "`{name}` is a permission of another kind: a {} role holds {} permissions only.",
                kind_text(kind),
                kind_text(kind)
            )));
        }
        if perm.entry().reserved {
            return Err(Error::new(
                ErrorCode::RolePermissionReserved,
                format!(
                    "`{name}` is held by the role `admin` only and cannot be given to another \
                     role. Remove it from the list."
                ),
            ));
        }
        set = set.with(perm);
    }
    Ok(set)
}

impl<S: Store + Clone + 'static> Auth<S> {
    /// Refuses while a live member runs a release that cannot read roles
    /// made here (AC-27).
    pub(crate) async fn require_roles_readable_everywhere(&self, actor: &Principal) -> Result<()> {
        self.require_serial_everywhere(
            actor,
            ROLES_SERIAL,
            "roles made here",
            ErrorCode::RoleClusterMixed,
        )
        .await
    }

    /// Refuses while a live member runs a release that does not know one of
    /// the permissions that a role or a token's entry would name (AC-48).
    pub(crate) async fn require_known_everywhere(
        &self,
        actor: &Principal,
        named: impl Fn(Perm) -> bool,
    ) -> Result<()> {
        for (perm, serial) in NEWER.into_iter().filter(|(perm, _)| named(*perm)) {
            self.require_serial_everywhere(
                actor,
                serial,
                &format!("the permission `{perm}`"),
                ErrorCode::RoleClusterMixed,
            )
            .await?;
        }
        Ok(())
    }

    /// Refuses, with `code`, while a live member runs a release before
    /// `serial`, which cannot read `what`. The names of the nodes are for who may read the
    /// status of the Hub, with the credential in use (AC-55).
    pub(crate) async fn require_serial_everywhere(
        &self,
        actor: &Principal,
        serial: u32,
        what: &str,
        code: ErrorCode,
    ) -> Result<()> {
        let members = self.inner.store.members().await.map_err(db)?;
        let old: Vec<String> = members
            .iter()
            .map(|(member, _)| member)
            .filter(|m| {
                m.ended_at.is_none()
                    && !matches!(m.state, MemberState::Gone | MemberState::Left)
                    && m.release.serial < serial
            })
            .map(|m| format!("`{}`", m.name))
            .collect();
        if old.is_empty() {
            return Ok(());
        }
        if require(actor, Perm::ServerStatusRead).is_err() {
            return Err(Error::new(
                code,
                format!(
                    "A node runs a release that cannot read {what}. Ask an administrator to \
                     finish the upgrade of every node, then try again."
                ),
            ));
        }
        Err(Error::new(
            code,
            format!(
                "node {} runs a release that cannot read {what}; finish the upgrade of \
                 every node, then try again",
                old.join(", node ")
            ),
        ))
    }

    /// The key a space role of this name has, or `role.not_found`.
    pub(crate) async fn space_role_key(&self, name: &str) -> Result<RoleRow> {
        match self
            .inner
            .store
            .role_by_name(RoleKind::Space, name)
            .await
            .map_err(db)?
        {
            Some(row) => Ok(row),
            None => Err(Error::new(
                ErrorCode::RoleNotFound,
                format!("There is no space role named `{name}`."),
            )),
        }
    }

    /// The sets a role of this shape holds and gives: its permissions, and
    /// what its reach and its every-space role resolve to now.
    async fn shape_sets(
        &self,
        kind: RoleKind,
        permissions: PermSet,
        reach: Option<&str>,
        every_space: Option<&str>,
    ) -> Result<RoleSets> {
        let store = &self.inner.store;
        let set_of = async |key: Option<&str>| -> Result<PermSet> {
            Ok(match key {
                None => PermSet::EMPTY,
                Some("*") => PermSet::kind(Kind::Space),
                Some(key) => store
                    .role(RoleKind::Space, key)
                    .await
                    .map_err(db)?
                    .map_or(PermSet::EMPTY, |row| row.permissions.set(RoleKind::Space)),
            })
        };
        Ok(match kind {
            // A galaxy role has sets of its own: `galaxy_sets`.
            RoleKind::Space | RoleKind::Galaxy => RoleSets {
                permissions,
                ..RoleSets::default()
            },
            RoleKind::Server => RoleSets {
                permissions,
                reach: set_of(reach).await?,
                every_space: set_of(every_space).await?,
            },
        })
    }

    /// AC-18 for a role edit: the actor, within its scope, holds everything
    /// the role would newly hold or give. Reach caps what the rules of
    /// every space give, so widening it also asks that the scope covers
    /// each widened permission in every space.
    fn require_holds_added(
        &self,
        actor: &Principal,
        act: &str,
        name: &str,
        kind: RoleKind,
        added: RoleSets,
    ) -> Result<()> {
        let power = actor.giving_power();
        let held = match kind {
            RoleKind::Server => power.server,
            // A role is held in any space: what the actor holds in every
            // space.
            RoleKind::Space => power.every_space,
            // Asked by `require_widen_galaxy_role`.
            RoleKind::Galaxy => PermSet::EMPTY,
        };
        let missing = added.permissions.difference(held)
            | added
                .reach
                .difference(power.reach & actor.grant().covers(None))
            | added.every_space.difference(power.every_space);
        if missing.is_empty() {
            return Ok(());
        }
        let missing = Missing(missing);
        Err(self.denied(
            actor,
            act,
            name,
            missing,
            ErrorCode::RoleNotHeld,
            format!(
                "You cannot give a role {missing} here: you do not hold it, or the token you \
                 are using does not cover it. Sign in with `openseat login --admin`."
            ),
        ))
    }

    /// DL-11 for an edit of a server or a space role: what a reach holds
    /// back in galaxies is not switched on by a credential that does not
    /// cover it. A wider reach, of a server role itself or of the space role
    /// that is the reach of one, needs a scope over all of it, for the
    /// holders are many. A smaller space role that a galaxy role with
    /// changes gives, or a smaller `collaborator`, is covered by more
    /// reaches (GX-14): it widens that galaxy role, which is an
    /// administrator's act.
    async fn require_galaxies_unmoved(
        &self,
        actor: &Principal,
        old: &RoleRow,
        before: RoleSets,
        after: RoleSets,
    ) -> Result<()> {
        const ACT: &str = "role.update";
        let wider = after.without(before);
        if old.kind == RoleKind::Server {
            if !wider.reach.is_empty() {
                self.require_galaxies_covered(actor, ACT, &old.name)?;
            }
            return Ok(());
        }
        let smaller = !before.without(after).permissions.is_empty();
        if wider.permissions.is_empty() && !smaller {
            return Ok(());
        }
        let roles = self.inner.store.list_roles().await.map_err(db)?;
        let key = Some(old.key.as_str());
        if !wider.permissions.is_empty()
            && roles
                .iter()
                .any(|r| r.kind == RoleKind::Server && r.reach.as_deref() == key)
        {
            self.require_galaxies_covered(actor, ACT, &old.name)?;
        }
        let holds_back = old.key == "collaborator"
            || roles.iter().any(|r| {
                r.kind == RoleKind::Galaxy
                    && r.space_role.as_deref() == key
                    && changes(r.permissions.set(RoleKind::Galaxy))
            });
        if smaller && holds_back {
            self.require_admin_for(
                actor,
                ACT,
                &old.name,
                "What a member of a galaxy may change there waits until the member's server role \
                 reaches all of this space role, so a smaller one could switch it on",
            )?;
        }
        Ok(())
    }

    /// Checks 6 to 8 of the order over what the role will be, and answers
    /// the keys of its reach and its every-space role.
    async fn shape_role(
        &self,
        kind: RoleKind,
        permissions: PermSet,
        reach: Option<&str>,
        every_space: Option<&str>,
    ) -> Result<(Option<String>, Option<String>)> {
        match kind {
            RoleKind::Space => {
                if !permissions.contains(Perm::SpaceOpen) {
                    return Err(invalid(
                        "A space role must hold `space.open`: a grant that cannot open the space \
                         grants nothing.",
                    ));
                }
                if reach.is_some() || every_space.is_some() {
                    return Err(invalid(
                        "A space role has no reach and no every-space role. They belong to server roles.",
                    ));
                }
                return Ok((None, None));
            }
            // The rest is the shape of a server role.
            RoleKind::Server => {}
            RoleKind::Galaxy => return Err(no_galaxy_role()),
        }
        let reach_key = match reach.unwrap_or("viewer") {
            "*" => "*".to_owned(),
            name => self.space_role_key(name).await?.key,
        };
        let every_key = match every_space {
            None => None,
            Some(name) => {
                let row = self.space_role_key(name).await?;
                let set = row.permissions.set(RoleKind::Space);
                if !set
                    .difference(PermSet::all().of_class(Class::Read))
                    .is_empty()
                {
                    return Err(invalid(format!(
                        "The every-space role of a role other than `admin` may hold read \
                         permissions only, and `{name}` holds more. Choose another role, or \
                         give `{name}` read permissions only."
                    )));
                }
                Some(row.key)
            }
        };
        if permissions.contains(Perm::ServerSpacesCreate)
            && reach_key != "*"
            && reach_key != "owner"
        {
            return Err(Error::new(
                ErrorCode::RoleReachTooNarrow,
                "A role that holds `server.spaces.create` must reach `owner` or `*`: whoever \
                 creates a space becomes its owner and must be able to manage it.",
            ));
        }
        Ok((Some(reach_key), every_key))
    }

    /// A name no other role of the kind has: `conflict.name_taken`, as the
    /// store answers when it writes.
    pub(crate) async fn require_free_name(&self, kind: RoleKind, name: &str) -> Result<()> {
        match self
            .inner
            .store
            .role_by_name(kind, name)
            .await
            .map_err(db)?
        {
            Some(_) => Err(db(StoreError::NameTaken)),
            None => Ok(()),
        }
    }

    /// Whether the role could be made: every refusal of
    /// [`Auth::create_role`], and nothing written. Answers the role as it
    /// would be, with a key that is not given to anything yet.
    pub async fn check_role_create(&self, actor: &Principal, new: &NewRole) -> Result<RoleRow> {
        require(actor, Perm::ServerRolesManage)?;
        if new.kind == RoleKind::Galaxy {
            return Err(no_galaxy_role());
        }
        self.require_known_everywhere(actor, |perm| {
            new.permissions.iter().any(|name| name == perm.name())
        })
        .await?;
        self.require_roles_readable_everywhere(actor).await?;
        check_role_texts(Some(&new.name), Some(&new.description))?;
        let permissions = parse_permissions(new.kind, &new.permissions)?;
        let (reach, every_space) = self
            .shape_role(
                new.kind,
                permissions,
                new.reach.as_deref(),
                new.every_space.as_deref(),
            )
            .await?;
        let shape = self
            .shape_sets(
                new.kind,
                permissions,
                reach.as_deref(),
                every_space.as_deref(),
            )
            .await?;
        self.require_holds_added(actor, "role.create", &new.name, new.kind, shape)?;
        // The store asks both again, in the step that writes.
        self.require_free_name(new.kind, &new.name).await?;
        self.require_room_for(new.kind).await?;
        Ok(RoleRow {
            reach,
            every_space,
            ..self.new_role_row(new.kind, &new.name, &new.description, permissions)
        })
    }

    /// `role.too_many` for a kind with as many roles as it may have.
    pub(crate) async fn require_room_for(&self, kind: RoleKind) -> Result<()> {
        if self.roles()?.count(kind) >= MAX_ROLES_PER_KIND {
            // The roles loaded here may be a moment old: a role deleted
            // since makes room.
            let roles = self.inner.store.list_roles().await.map_err(db)?;
            if roles.iter().filter(|r| r.kind == kind).count() >= MAX_ROLES_PER_KIND {
                return Err(too_many(kind));
            }
        }
        Ok(())
    }

    /// The row of a role to make, which names no other role yet.
    pub(crate) fn new_role_row(
        &self,
        kind: RoleKind,
        name: &str,
        description: &str,
        permissions: PermSet,
    ) -> RoleRow {
        let now = self.now();
        RoleRow {
            kind,
            key: uuid::Uuid::now_v7().to_string(),
            name: name.to_owned(),
            description: description.to_owned(),
            permissions: RolePerms::Set(permissions),
            reach: None,
            every_space: None,
            space_role: None,
            locked: false,
            seeded: false,
            revision: 1,
            created_at: now,
            updated_at: now,
        }
    }

    /// Makes a role. The actor must hold `server.roles.manage`.
    pub async fn create_role(&self, actor: &Principal, new: NewRole) -> Result<RoleRow> {
        let row = self.check_role_create(actor, &new).await?;
        self.write_new_role(actor, row).await
    }

    /// Writes a role that every check let pass, and records it.
    pub(crate) async fn write_new_role(&self, actor: &Principal, row: RoleRow) -> Result<RoleRow> {
        let written = match self.inner.store.insert_role(&row).await {
            Ok(written) => written,
            Err(StoreError::TooMany) => return Err(too_many(row.kind)),
            Err(e) => return Err(db(e)),
        };
        // The roles first: nothing between the write and their load may end
        // the call. A load that fails is answered after the event.
        let loaded = self.roles_changed(written.access_revision).await;
        let mut detail = json!({
            "kind": kind_text(row.kind),
            "key": row.key,
            "name": row.name,
            "permissions": names(row.permissions.set(row.kind)),
        });
        if row.kind == RoleKind::Galaxy {
            detail["space_role"] = self.role_name_of(&row.space_role).await;
        } else {
            detail["reach"] = self.role_name_of(&row.reach).await;
            detail["every_space"] = self.role_name_of(&row.every_space).await;
        }
        self.record(self.event_by("role.created", actor).detail(detail));
        loaded?;
        Ok(RoleRow {
            revision: written.revision,
            ..row
        })
    }

    /// The name of the space role a key names, `*` as it is, `null` for none.
    pub(crate) async fn role_name_of(&self, key: &Option<String>) -> serde_json::Value {
        match key.as_deref() {
            None => serde_json::Value::Null,
            Some("*") => json!("*"),
            Some(key) => match self.inner.store.role(RoleKind::Space, key).await {
                Ok(Some(row)) => json!(row.name),
                _ => json!(key),
            },
        }
    }

    /// Whether the change could be made to the role at `revision`: every
    /// refusal of [`Auth::update_role`], and nothing written. Answers the
    /// role as it is and as the change would leave it.
    pub async fn check_role_update(
        &self,
        actor: &Principal,
        kind: RoleKind,
        name: &str,
        revision: i64,
        change: &RoleChange,
    ) -> Result<PlannedChange> {
        require(actor, Perm::ServerRolesManage)?;
        let store = &self.inner.store;
        let old = store.role_by_name(kind, name).await.map_err(db)?;
        // What the role will hold: to take the permission away is allowed.
        self.require_known_everywhere(actor, |perm| match &change.permissions {
            Some(given) => given.iter().any(|name| name == perm.name()),
            None => old
                .as_ref()
                .is_some_and(|role| role.permissions.set(role.kind).contains(perm)),
        })
        .await?;
        self.require_roles_readable_everywhere(actor).await?;
        let Some(old) = old else {
            return Err(not_found("role with this name"));
        };
        crate::admin::at_revision(old.revision, revision)?;
        if old.locked {
            return Err(locked(&old));
        }
        let renamed = change.name.as_deref().filter(|n| *n != old.name);
        if old.seeded && renamed.is_some() {
            return Err(seeded(&old, "renamed"));
        }
        check_role_texts(renamed, None)?;
        if renamed.is_some() {
            self.refuse_while_a_default(&old, "renamed")?;
        }
        check_role_texts(None, change.description.as_deref())?;
        let old_perms = old.permissions.set(kind);
        let permissions = match &change.permissions {
            Some(given) => parse_permissions(kind, given)?,
            None => old_perms,
        };
        // AC-12: a space role that a server role (other than `admin`)
        // reaches every space with holds read permissions only, so an edit
        // that adds more is refused, as a choice of such a role is.
        let adds_changes = match kind {
            RoleKind::Space => !permissions
                .difference(PermSet::all().of_class(Class::Read))
                .is_empty(),
            RoleKind::Server => false,
            RoleKind::Galaxy => return Err(no_galaxy_role()),
        };
        if adds_changes {
            let snapshot = self.roles()?;
            let holders: Vec<String> = snapshot
                .server_roles()
                .filter(|entry| entry.key != "admin")
                .filter(|entry| entry.every_space_key.as_deref() == Some(old.key.as_str()))
                .map(|entry| format!("`{}`", entry.name))
                .collect();
            if !holders.is_empty() {
                return Err(invalid(format!(
                    "`{}` is the every-space role of {}, which may hold read permissions only. \
                     Give it read permissions only, or choose another every-space role first.",
                    old.name,
                    holders.join(", ")
                )));
            }
        }
        let reach_name = match &change.reach {
            Some(name) => Some(name.clone()),
            None => match old.reach.as_deref() {
                None => None,
                Some("*") => Some("*".to_owned()),
                Some(key) => Some(
                    store
                        .role(RoleKind::Space, key)
                        .await
                        .map_err(db)?
                        .map_or_else(|| key.to_owned(), |r| r.name),
                ),
            },
        };
        let every_name = match &change.every_space {
            Some(set) => set.clone(),
            None => match old.every_space.as_deref() {
                None => None,
                Some(key) => Some(
                    store
                        .role(RoleKind::Space, key)
                        .await
                        .map_err(db)?
                        .map_or_else(|| key.to_owned(), |r| r.name),
                ),
            },
        };
        // A role as it stands keeps a reach or every-space role it already
        // has even where today's rule would not allow it (a seeded role of
        // an earlier release); only what is changed is checked anew.
        let shape_kept =
            change.reach.is_none() && change.every_space.is_none() && change.permissions.is_none();
        let (reach, every_space) = match kind {
            RoleKind::Server if shape_kept => (old.reach.clone(), old.every_space.clone()),
            RoleKind::Server | RoleKind::Space => {
                self.shape_role(
                    kind,
                    permissions,
                    reach_name.as_deref(),
                    every_name.as_deref(),
                )
                .await?
            }
            RoleKind::Galaxy => return Err(no_galaxy_role()),
        };
        match kind {
            RoleKind::Space => {
                if change.permissions.is_some() && !permissions.contains(Perm::SpaceOpen) {
                    return Err(invalid("A space role must hold `space.open`."));
                }
            }
            RoleKind::Server => {}
            RoleKind::Galaxy => return Err(no_galaxy_role()),
        }
        // AC-18: what the change adds lies within what the actor may give.
        let before = self
            .shape_sets(
                kind,
                old_perms,
                old.reach.as_deref(),
                old.every_space.as_deref(),
            )
            .await?;
        let after = self
            .shape_sets(kind, permissions, reach.as_deref(), every_space.as_deref())
            .await?;
        self.require_holds_added(actor, "role.update", &old.name, kind, after.without(before))?;
        self.require_galaxies_unmoved(actor, &old, before, after)
            .await?;
        let mut row = old.clone();
        if let Some(new_name) = renamed {
            self.require_free_name(kind, new_name).await?;
            row.name = new_name.to_owned();
        }
        if let Some(text) = &change.description {
            row.description = text.clone();
        }
        row.permissions = RolePerms::Set(permissions);
        row.reach = reach;
        row.every_space = every_space;
        Ok(PlannedChange {
            was: old,
            becomes: row,
        })
    }

    /// Changes a role. `revision` is the revision the caller read.
    pub async fn update_role(
        &self,
        actor: &Principal,
        kind: RoleKind,
        name: &str,
        revision: i64,
        change: RoleChange,
    ) -> Result<RoleRow> {
        self.update_role_of(actor, kind, name, None, revision, change)
            .await
    }

    /// As [`Auth::update_role`], for a caller who read the role's key: a
    /// role made again under the name is another role, at the same revision
    /// too (`conflict.revision`).
    pub async fn update_noted_role(
        &self,
        actor: &Principal,
        kind: RoleKind,
        name: &str,
        key: &str,
        revision: i64,
        change: RoleChange,
    ) -> Result<RoleRow> {
        self.update_role_of(actor, kind, name, Some(key), revision, change)
            .await
    }

    async fn update_role_of(
        &self,
        actor: &Principal,
        kind: RoleKind,
        name: &str,
        key: Option<&str>,
        revision: i64,
        change: RoleChange,
    ) -> Result<RoleRow> {
        let PlannedChange {
            was: old,
            becomes: mut row,
        } = self
            .check_role_update(actor, kind, name, revision, &change)
            .await?;
        of_key(&old, key)?;
        let (old_perms, permissions) = (old.permissions.set(kind), row.permissions.set(kind));
        row.updated_at = self.now();
        let store = &self.inner.store;
        let written = match store.update_role(&row).await {
            Ok(written) => written,
            Err(StoreError::TooMany) => return Err(too_many(kind)),
            Err(e) => return Err(db(e)),
        };
        // The change is written: the roles first, then what only the event
        // needs, which is left out where it cannot be read.
        let loaded = self.roles_changed(written.access_revision).await;
        let held = store.role_use(kind, &row.key).await.ok();
        let followers = store
            .tokens_of_role(kind, &row.key, self.now(), MAX_LISTED_TOKENS as u32)
            .await
            .ok();
        self.record(self.event_by("role.updated", actor).detail(json!({
            "kind": kind_text(kind),
            "key": row.key,
            "name": { "old": old.name, "new": row.name },
            "permissions": {
                "added": names(permissions.difference(old_perms)),
                "removed": names(old_perms.difference(permissions)),
            },
            "reach": {
                "old": self.role_name_of(&old.reach).await,
                "new": self.role_name_of(&row.reach).await,
            },
            "every_space": {
                "old": self.role_name_of(&old.every_space).await,
                "new": self.role_name_of(&row.every_space).await,
            },
            "holders": held.as_ref().map(holders),
            "tokens": followers.map(|(tokens, count)| listed(&tokens, count)),
        })));
        loaded?;
        Ok(RoleRow {
            revision: written.revision,
            ..row
        })
    }

    /// Whether the role could be deleted: every refusal of
    /// [`Auth::delete_role`], and nothing written. Answers what holds the
    /// role now and the role that would take its place.
    pub async fn check_role_delete(
        &self,
        actor: &Principal,
        kind: RoleKind,
        name: &str,
        replace_with: Option<&str>,
    ) -> Result<PlannedDelete> {
        self.plan_role_delete(actor, kind, name, None, None, replace_with)
            .await
    }

    async fn plan_role_delete(
        &self,
        actor: &Principal,
        kind: RoleKind,
        name: &str,
        key: Option<&str>,
        revision: Option<i64>,
        replace_with: Option<&str>,
    ) -> Result<PlannedDelete> {
        require(actor, Perm::ServerRolesManage)?;
        let store = &self.inner.store;
        let Some(role) = store.role_by_name(kind, name).await.map_err(db)? else {
            return Err(not_found("role with this name"));
        };
        of_key(&role, key)?;
        if let Some(revision) = revision {
            crate::admin::at_revision(role.revision, revision)?;
        }
        if role.locked {
            return Err(locked(&role));
        }
        if role.seeded {
            return Err(seeded(&role, "deleted"));
        }
        self.refuse_while_a_default(&role, "deleted")?;
        let held = store.role_use(kind, &role.key).await.map_err(db)?;
        // A role that another role names stays where it is, with a
        // replacement too (AC-20).
        if !held.named_by.is_empty() {
            return Err(self.in_use(&role, &held).await);
        }
        let replacement = match replace_with {
            None => {
                if held.users + held.groups + held.rules + held.members > 0 {
                    return Err(self.in_use(&role, &held).await);
                }
                None
            }
            Some(other) => {
                let Some(other) = store.role_by_name(kind, other).await.map_err(db)? else {
                    return Err(Error::new(
                        ErrorCode::RoleNotFound,
                        format!("There is no {} role named `{other}`.", kind_text(kind)),
                    ));
                };
                if other.key == role.key {
                    return Err(invalid("A role cannot replace itself."));
                }
                // The holders move to a role that older nodes may not read.
                self.require_roles_readable_everywhere(actor).await?;
                match kind {
                    RoleKind::Server => {
                        if held.groups > 0
                            && other.key == "admin"
                            && !self.inner.config.groups_may_hold_admin
                        {
                            return Err(Error::new(
                                ErrorCode::RoleInvalid,
                                "A group holds `admin` only while the Hub's configuration sets \
                                 `auth.groups_may_hold_admin`, so groups cannot be moved to it.",
                            ));
                        }
                        // Moving the holders gives them the replacement.
                        if held.users + held.groups > 0
                            && let Some(given) = ServerRole::parse(&other.key)
                        {
                            self.require_give_server(actor, given, "role.delete", &role.name)?;
                            // The holders' reach becomes the replacement's.
                            let reach = |key: &str| {
                                actor.roles.server(key).map(|e| e.reach).unwrap_or_default()
                            };
                            let widened = RoleSets {
                                reach: reach(&other.key).difference(reach(&role.key)),
                                ..RoleSets::default()
                            };
                            self.require_holds_added(
                                actor,
                                "role.delete",
                                &role.name,
                                kind,
                                widened,
                            )?;
                            if !widened.reach.is_empty() {
                                self.require_galaxies_covered(actor, "role.delete", &role.name)?;
                            }
                        }
                    }
                    // A space role that takes over rules gives its
                    // permissions.
                    RoleKind::Space => {
                        if held.rules > 0 {
                            let shape = RoleSets {
                                permissions: other.permissions.set(kind),
                                ..RoleSets::default()
                            };
                            self.require_holds_added(
                                actor,
                                "role.delete",
                                &role.name,
                                kind,
                                shape,
                            )?;
                        }
                    }
                    RoleKind::Galaxy => {
                        let becomes = self.galaxy_sets(&other).await?;
                        let becomes = becomes
                            .ok_or_else(|| crate::galaxy_roles::lost_space_role(&other.name))?;
                        // Each member gets the replacement, as by an edit.
                        if held.members > 0 {
                            let was = self.galaxy_sets(&role).await?;
                            self.require_widen_galaxy_role(
                                actor,
                                "role.delete",
                                &role.name,
                                was,
                                becomes,
                            )?;
                        }
                    }
                }
                Some(other)
            }
        };
        Ok(PlannedDelete {
            role,
            held,
            replacement,
        })
    }

    /// Deletes a role. What holds it is moved to `replace_with`, a role of
    /// the same kind; without one, a role that is held is refused. A role
    /// that another role names is refused with one too (AC-20). With a
    /// `revision`, the role must still have it (`conflict.revision`).
    pub async fn delete_role(
        &self,
        actor: &Principal,
        kind: RoleKind,
        name: &str,
        revision: Option<i64>,
        replace_with: Option<&str>,
    ) -> Result<Moved> {
        self.delete_role_of(actor, kind, name, None, revision, replace_with)
            .await
    }

    /// As [`Auth::delete_role`], for a caller who read the role: its key
    /// and its revision must be the ones read (`conflict.revision`).
    pub async fn delete_noted_role(
        &self,
        actor: &Principal,
        kind: RoleKind,
        name: &str,
        key: &str,
        revision: i64,
        replace_with: Option<&str>,
    ) -> Result<Moved> {
        self.delete_role_of(actor, kind, name, Some(key), Some(revision), replace_with)
            .await
    }

    async fn delete_role_of(
        &self,
        actor: &Principal,
        kind: RoleKind,
        name: &str,
        key: Option<&str>,
        revision: Option<i64>,
        replace_with: Option<&str>,
    ) -> Result<Moved> {
        let PlannedDelete {
            role,
            held,
            replacement,
        } = self
            .plan_role_delete(actor, kind, name, key, revision, replace_with)
            .await?;
        let store = &self.inner.store;
        // Who may give the replacement was asked only if something holds the
        // role. If nothing did, the store is given none: a holder that came
        // since is then `role.in_use` and is not moved unchecked.
        let is_held = match kind {
            RoleKind::Server => held.users + held.groups > 0,
            RoleKind::Space => held.rules > 0,
            RoleKind::Galaxy => held.members > 0,
        };
        let moves_to = replacement.as_ref().filter(|_| is_held);
        let written = store
            .delete_role(
                kind,
                &role.key,
                role.revision,
                moves_to.map(|r| r.key.as_str()),
                self.now(),
            )
            .await;
        let deleted = match written {
            Ok(deleted) => deleted,
            // Held or named since the checks: the same answer as theirs.
            Err(StoreError::InUse) => {
                let held = store.role_use(kind, &role.key).await.map_err(db)?;
                return Err(self.in_use(&role, &held).await);
            }
            Err(e) => return Err(db(e)),
        };
        let loaded = self.roles_changed(deleted.access_revision).await;
        // This node drops the revoked tokens at once; another does as it
        // does for any revoked token.
        for token in &deleted.revoked {
            self.inner.cache.invalidate_token(token.id);
        }
        let revoked_count = deleted.revoked.len() as u64;
        let mut followers = Vec::new();
        let mut owners = HashMap::new();
        for token in &deleted.revoked {
            let owner = self.owner_name(&mut owners, token.user_id).await;
            let mut detail = token_detail(token, &owner);
            detail["reason"] = json!("role_deleted");
            detail["role"] = json!(role.key);
            self.record(self.event_by("token.revoked", actor).detail(detail));
            if followers.len() < MAX_LISTED_TOKENS {
                followers.push(follower(token, owner));
            }
        }
        let mut moved = Moved {
            revoked: followers,
            revoked_count,
            ..Moved::default()
        };
        if replacement.is_some() {
            moved.users = held.users;
            moved.groups = held.groups;
            moved.rules = held.rules;
            moved.members = held.members;
        }
        let moved_event = if kind == RoleKind::Galaxy {
            json!({ "members": moved.members })
        } else {
            json!({ "users": moved.users, "groups": moved.groups, "rules": moved.rules })
        };
        self.record(self.event_by("role.deleted", actor).detail(json!({
            "kind": kind_text(kind),
            "key": role.key,
            "name": role.name,
            "replacement": replacement.as_ref().map(|r| r.name.clone()),
            "moved": moved_event,
            "tokens": listed(&deleted.revoked, revoked_count),
        })));
        loaded?;
        Ok(moved)
    }

    /// The tokens as `GET /roles/{kind}/{name}` lists them.
    pub async fn role_followers(&self, tokens: &[Token]) -> Vec<RoleFollower> {
        let mut owners = HashMap::new();
        let mut followers = Vec::with_capacity(tokens.len());
        for token in tokens {
            let owner = self.owner_name(&mut owners, token.user_id).await;
            followers.push(follower(token, owner));
        }
        followers
    }

    /// The name of an account, read once; empty where it cannot be read.
    async fn owner_name(&self, seen: &mut HashMap<UserId, String>, id: UserId) -> String {
        if let Some(name) = seen.get(&id) {
            return name.clone();
        }
        let name = match self.inner.store.user(id).await {
            Ok(Some(user)) => user.name,
            _ => String::new(),
        };
        seen.insert(id, name.clone());
        name
    }

    /// A server role that a provider of this node names as `default_role` is
    /// neither renamed nor deleted: the configuration would name nothing.
    /// Moving the holders does not help, so `replace_with` does not lift it.
    fn refuse_while_a_default(&self, role: &RoleRow, what: &str) -> Result<()> {
        if role.kind != RoleKind::Server {
            return Ok(());
        }
        let Some(provider) = self
            .inner
            .providers
            .iter()
            .find(|p| p.config.default_role == role.name)
        else {
            return Ok(());
        };
        Err(Error::new(
            ErrorCode::RoleInUse,
            format!(
                "The server role `{}` is the `default_role` of the sign-in provider `{}`, so it \
                 cannot be {what}. Change `default_role` in the Hub's configuration first.",
                role.name,
                provider.id()
            ),
        ))
    }

    async fn in_use(&self, role: &RoleRow, held: &RoleUse) -> Error {
        let mut parts = Vec::new();
        if held.users > 0 {
            parts.push(plural(held.users, "account", "accounts"));
        }
        if held.groups > 0 {
            parts.push(plural(held.groups, "group", "groups"));
        }
        if held.rules > 0 {
            parts.push(format!(
                "{} in {}",
                plural(held.rules, "rule", "rules"),
                plural(held.spaces, "space", "spaces")
            ));
        }
        if held.members > 0 {
            parts.push(format!(
                "{} of {}",
                plural(held.members, "member", "members"),
                plural(held.galaxies, "galaxy", "galaxies")
            ));
        }
        let mut named = Vec::new();
        for (kind, key) in &held.named_by {
            let name = match self.inner.store.role(*kind, key).await {
                Ok(Some(row)) => row.name,
                _ => key.clone(),
            };
            named.push(format!("the {} role `{name}`", kind_text(*kind)));
        }
        let mut why = Vec::new();
        if !parts.is_empty() {
            why.push(format!("held by {}", parts.join(", ")));
        }
        if !named.is_empty() {
            why.push(format!("named by {}", named.join(", ")));
        }
        // A replacement does not help a role that another role names.
        let what_to_do = if named.is_empty() {
            "Delete it with a replacement (`--replace-with`), or change what uses it first."
        } else {
            "A role that another role names is not deleted: change or delete the roles that name \
             it first."
        };
        Error::new(
            ErrorCode::RoleInUse,
            format!(
                "The {} role `{}` is in use: {}. {what_to_do}",
                kind_text(role.kind),
                role.name,
                why.join("; ")
            ),
        )
    }
}

/// Refuses a role that is not the one with this key.
pub(crate) fn of_key(role: &RoleRow, key: Option<&str>) -> Result<()> {
    match key {
        Some(key) if key != role.key => Err(db(StoreError::Conflict)),
        _ => Ok(()),
    }
}

fn holders(held: &RoleUse) -> serde_json::Value {
    json!({
        "users": held.users, "groups": held.groups, "rules": held.rules, "spaces": held.spaces,
    })
}

fn follower(token: &Token, user: String) -> RoleFollower {
    RoleFollower {
        id: token.id,
        user,
        label: token.label.clone(),
    }
}

/// The tokens that follow a role, as an event's detail holds them.
fn listed(tokens: &[Token], count: u64) -> serde_json::Value {
    let ids: Vec<String> = tokens
        .iter()
        .take(MAX_LISTED_TOKENS)
        .map(|token| token.id.to_string())
        .collect();
    json!({ "count": count, "ids": ids })
}

pub(crate) fn locked(role: &RoleRow) -> Error {
    Error::new(
        ErrorCode::RoleLocked,
        format!(
            "The role `{}` holds every permission and cannot be changed or deleted. To give \
             less, make another role with a smaller set.",
            role.name
        ),
    )
}

pub(crate) fn seeded(role: &RoleRow, what: &str) -> Error {
    Error::new(
        ErrorCode::RoleSeeded,
        format!(
            "The role `{}` comes with the Hub and cannot be {what}. You may change its \
             permissions, or make a new role.",
            role.name
        ),
    )
}

fn too_many(kind: RoleKind) -> Error {
    Error::new(
        ErrorCode::RoleTooMany,
        format!(
            "The Hub holds at most {MAX_ROLES_PER_KIND} {} roles, the seeded ones included. \
             Delete a role that nobody holds, then try again.",
            kind_text(kind)
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Hub, hub, hub_with_provider};
    use openseat_store::model::{Principal as RulePrincipal, ServerRole, SpaceRole};
    use openseat_store::repo::{AccessRepo, GroupRepo, MemberRepo, RoleRepo};
    use openseat_store::testing_roles::{self, KeyAt};
    use openseat_types::api::tokens::TokenScope;
    use openseat_types::project::Visibility;
    use openseat_types::release::ROLES_SERIAL;
    use openseat_types::{ErrorCode, permissions::RoleKind};

    fn new_role(kind: RoleKind, name: &str, perms: &[&str]) -> NewRole {
        NewRole {
            kind,
            name: name.to_owned(),
            description: String::new(),
            permissions: perms.iter().map(|p| (*p).to_owned()).collect(),
            reach: None,
            every_space: None,
        }
    }

    async fn admin(hub: &Hub) -> crate::Principal {
        let adm = hub.user("adm", ServerRole::Admin).await;
        hub.principal(&adm).await
    }

    const LOG_READER: &[&str] = &["space.open", "space.logs.read", "space.deployments.read"];

    #[tokio::test]
    async fn a_role_is_made_edited_and_deleted_with_its_events() {
        let hub = hub().await;
        let adm = admin(&hub).await;
        let made = hub
            .auth
            .create_role(&adm, new_role(RoleKind::Space, "log-reader", LOG_READER))
            .await
            .unwrap();
        assert!(uuid::Uuid::parse_str(&made.key).is_ok(), "{}", made.key);
        assert_eq!(made.revision, 1);
        // The snapshot holds it at once.
        let roles = hub.auth.roles().unwrap();
        assert!(roles.space_by_name("log-reader").is_some());
        let created = hub.events.details("role.created");
        assert_eq!(created.len(), 1);
        assert_eq!(created[0]["name"], "log-reader");
        assert_eq!(created[0]["key"], made.key);
        assert_eq!(created[0]["kind"], "space");
        assert_eq!(
            created[0]["permissions"],
            serde_json::json!(["space.deployments.read", "space.logs.read", "space.open"])
        );

        let mut more: Vec<String> = LOG_READER.iter().map(|p| (*p).to_owned()).collect();
        more.push("space.secrets.edit".to_owned());
        let edited = hub
            .auth
            .update_role(
                &adm,
                RoleKind::Space,
                "log-reader",
                1,
                RoleChange {
                    permissions: Some(more),
                    ..RoleChange::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(edited.revision, 2);
        let updated = hub.events.details("role.updated");
        assert_eq!(
            updated[0]["permissions"]["added"],
            serde_json::json!(["space.secrets.edit"])
        );
        assert_eq!(updated[0]["permissions"]["removed"], serde_json::json!([]));
        assert_eq!(updated[0]["holders"]["rules"], 0);

        let renamed = hub
            .auth
            .update_role(
                &adm,
                RoleKind::Space,
                "log-reader",
                2,
                RoleChange {
                    name: Some("log-auditor".to_owned()),
                    ..RoleChange::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(renamed.name, "log-auditor");
        assert_eq!(
            hub.events.details("role.updated")[1]["name"]["new"],
            "log-auditor"
        );
        assert!(
            hub.auth
                .roles()
                .unwrap()
                .space_by_name("log-auditor")
                .is_some()
        );
        assert!(
            hub.auth
                .roles()
                .unwrap()
                .space_by_name("log-reader")
                .is_none()
        );

        let moved = hub
            .auth
            .delete_role(&adm, RoleKind::Space, "log-auditor", None, None)
            .await
            .unwrap();
        assert_eq!(moved, Moved::default());
        assert_eq!(hub.events.count("role.deleted"), 1);
        assert!(
            hub.auth
                .roles()
                .unwrap()
                .space_by_name("log-auditor")
                .is_none()
        );
        assert!(
            hub.store
                .role(RoleKind::Space, &made.key)
                .await
                .unwrap()
                .is_none()
        );
    }

    async fn refused(
        hub: &Hub,
        adm: &crate::Principal,
        what: &str,
        code: ErrorCode,
        result: openseat_types::Result<impl std::fmt::Debug>,
    ) {
        let error = result.expect_err(what);
        assert_eq!(error.code, code, "{what}: {error}");
        let _ = (hub, adm);
    }

    #[tokio::test]
    async fn what_the_design_refuses_is_refused_and_changes_nothing() {
        let hub = hub().await;
        let adm = admin(&hub).await;
        let before = hub.store.access_revision().await.unwrap();
        let a = &adm;
        let h = &hub;
        let auth = &hub.auth;
        refused(
            h,
            a,
            "no space.open",
            ErrorCode::RoleInvalid,
            auth.create_role(
                a,
                new_role(RoleKind::Space, "no-open", &["space.logs.read"]),
            )
            .await,
        )
        .await;
        // `create_galaxy_role` makes them. GX1: B6 sends requests there.
        refused(
            h,
            a,
            "a galaxy role",
            ErrorCode::RoleInvalid,
            auth.create_role(a, new_role(RoleKind::Galaxy, "opener", &["galaxy.open"]))
                .await,
        )
        .await;
        refused(
            h,
            a,
            "reserved",
            ErrorCode::RolePermissionReserved,
            auth.create_role(
                a,
                new_role(RoleKind::Server, "sneaky", &["server.roles.manage"]),
            )
            .await,
        )
        .await;
        refused(
            h,
            a,
            "unknown",
            ErrorCode::RolePermissionUnknown,
            auth.create_role(
                a,
                new_role(RoleKind::Space, "typo", &["space.open", "space.nope"]),
            )
            .await,
        )
        .await;
        refused(
            h,
            a,
            "other kind",
            ErrorCode::RoleInvalid,
            auth.create_role(
                a,
                new_role(
                    RoleKind::Space,
                    "mixed",
                    &["space.open", "server.status.read"],
                ),
            )
            .await,
        )
        .await;
        refused(
            h,
            a,
            "edit admin",
            ErrorCode::RoleLocked,
            auth.update_role(
                a,
                RoleKind::Server,
                "admin",
                1,
                RoleChange {
                    description: Some("x".into()),
                    ..RoleChange::default()
                },
            )
            .await,
        )
        .await;
        refused(
            h,
            a,
            "edit owner",
            ErrorCode::RoleLocked,
            auth.update_role(
                a,
                RoleKind::Space,
                "owner",
                1,
                RoleChange {
                    description: Some("x".into()),
                    ..RoleChange::default()
                },
            )
            .await,
        )
        .await;
        refused(
            h,
            a,
            "delete admin",
            ErrorCode::RoleLocked,
            auth.delete_role(a, RoleKind::Server, "admin", None, None)
                .await,
        )
        .await;
        refused(
            h,
            a,
            "rename collaborator",
            ErrorCode::RoleSeeded,
            auth.update_role(
                a,
                RoleKind::Space,
                "collaborator",
                1,
                RoleChange {
                    name: Some("builder".into()),
                    ..RoleChange::default()
                },
            )
            .await,
        )
        .await;
        refused(
            h,
            a,
            "delete viewer",
            ErrorCode::RoleSeeded,
            auth.delete_role(a, RoleKind::Space, "viewer", None, None)
                .await,
        )
        .await;
        for bad in ["Deployer", "-x", "x-", "", "unknown", "owner", "log reader"] {
            refused(
                h,
                a,
                bad,
                ErrorCode::RoleInvalid,
                auth.create_role(a, new_role(RoleKind::Space, bad, &["space.open"]))
                    .await,
            )
            .await;
        }
        let mut long = new_role(RoleKind::Space, "long-one", &["space.open"]);
        long.description = "d".repeat(201);
        refused(
            h,
            a,
            "description",
            ErrorCode::RoleInvalid,
            auth.create_role(a, long).await,
        )
        .await;
        refused(
            h,
            a,
            "publisher narrowed",
            ErrorCode::RoleReachTooNarrow,
            auth.update_role(
                a,
                RoleKind::Server,
                "publisher",
                1,
                RoleChange {
                    reach: Some("viewer".into()),
                    ..RoleChange::default()
                },
            )
            .await,
        )
        .await;
        refused(
            h,
            a,
            "creator without reach",
            ErrorCode::RoleReachTooNarrow,
            auth.create_role(
                a,
                new_role(RoleKind::Server, "maker", &["server.spaces.create"]),
            )
            .await,
        )
        .await;
        let mut greedy = new_role(RoleKind::Server, "greedy", &["server.status.read"]);
        greedy.every_space = Some("collaborator".into());
        refused(
            h,
            a,
            "every-space beyond read",
            ErrorCode::RoleInvalid,
            auth.create_role(a, greedy).await,
        )
        .await;
        let mut lost = new_role(RoleKind::Server, "lost", &["server.status.read"]);
        lost.reach = Some("nowhere".into());
        refused(
            h,
            a,
            "reach names no role",
            ErrorCode::RoleNotFound,
            auth.create_role(a, lost).await,
        )
        .await;
        refused(
            h,
            a,
            "no such role",
            ErrorCode::RequestNotFound,
            auth.update_role(a, RoleKind::Space, "ghost", 1, RoleChange::default())
                .await,
        )
        .await;
        assert_eq!(hub.store.access_revision().await.unwrap(), before);

        // The limit: seeded roles count.
        let seeded = hub
            .store
            .list_roles()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.kind == RoleKind::Space)
            .count();
        for i in 0..(openseat_store::model::MAX_ROLES_PER_KIND - seeded) {
            auth.create_role(
                a,
                new_role(RoleKind::Space, &format!("r-{i}"), &["space.open"]),
            )
            .await
            .unwrap();
        }
        refused(
            h,
            a,
            "one more",
            ErrorCode::RoleTooMany,
            auth.create_role(a, new_role(RoleKind::Space, "one-more", &["space.open"]))
                .await,
        )
        .await;
    }

    #[tokio::test]
    async fn a_role_in_use_is_moved_to_its_replacement() {
        let hub = hub().await;
        let adm = admin(&hub).await;
        let reader = hub
            .auth
            .create_role(&adm, new_role(RoleKind::Space, "log-reader", LOG_READER))
            .await
            .unwrap();
        let mut auditor = new_role(RoleKind::Server, "auditor", &[]);
        auditor.every_space = Some("log-reader".into());
        hub.auth.create_role(&adm, auditor).await.unwrap();
        // Two rules in one space hold the role.
        let owner = hub.user("pub-owner", ServerRole::Publisher).await;
        let space = hub.space("sales", &owner, Visibility::Private).await;
        let (one, two) = (
            hub.user("vwr", ServerRole::Viewer).await,
            hub.user("vwr2", ServerRole::Viewer).await,
        );
        for user in [&one, &two] {
            hub.grant(&space, RulePrincipal::User(user.id), SpaceRole::Viewer)
                .await;
            testing_roles::write_key(
                &hub.store,
                KeyAt::Rule {
                    space: space.id,
                    principal: RulePrincipal::User(user.id),
                },
                &reader.key,
            )
            .await
            .unwrap();
        }
        let error = hub
            .auth
            .delete_role(&adm, RoleKind::Space, "log-reader", None, None)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::RoleInUse);
        let text = error.to_string();
        assert!(text.contains("auditor"), "{text}");
        assert!(text.contains("2 rules in 1 space"), "{text}");
        // Change the role that names it, then delete with a replacement.
        let auditor = hub
            .store
            .role_by_name(RoleKind::Server, "auditor")
            .await
            .unwrap()
            .unwrap();
        hub.auth
            .update_role(
                &adm,
                RoleKind::Server,
                "auditor",
                auditor.revision,
                RoleChange {
                    every_space: Some(Some("viewer".into())),
                    ..RoleChange::default()
                },
            )
            .await
            .unwrap();
        let moved = hub
            .auth
            .delete_role(&adm, RoleKind::Space, "log-reader", None, Some("viewer"))
            .await
            .unwrap();
        assert_eq!(
            moved,
            Moved {
                users: 0,
                groups: 0,
                rules: 2,
                members: 0,
                revoked: Vec::new(),
                revoked_count: 0
            }
        );
        for user in [&one, &two] {
            let key = testing_roles::stored_key(
                &hub.store,
                KeyAt::Rule {
                    space: space.id,
                    principal: RulePrincipal::User(user.id),
                },
            )
            .await
            .unwrap();
            assert_eq!(key.as_deref(), Some("viewer"));
        }
        let deleted = hub.events.details("role.deleted");
        assert_eq!(deleted[0]["replacement"], "viewer");
        assert_eq!(deleted[0]["moved"]["rules"], 2);
        // A replacement of the other kind is no role of this kind.
        let error = hub
            .auth
            .delete_role(&adm, RoleKind::Server, "auditor", None, Some("nowhere"))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::RoleNotFound);
    }

    #[tokio::test]
    async fn a_role_a_default_role_names_is_neither_deleted_nor_renamed() {
        let hub = hub_with_provider("log-auditors").await;
        let adm = admin(&hub).await;
        hub.auth
            .create_role(&adm, new_role(RoleKind::Server, "log-auditors", &[]))
            .await
            .unwrap();
        hub.auth
            .create_role(&adm, new_role(RoleKind::Server, "other-auditors", &[]))
            .await
            .unwrap();
        // Neither the delete (with or without a replacement) nor the rename.
        for replace in [None, Some("other-auditors")] {
            let error = hub
                .auth
                .delete_role(&adm, RoleKind::Server, "log-auditors", None, replace)
                .await
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::RoleInUse);
            assert!(error.message.contains("`corp`"), "{}", error.message);
        }
        let rename = RoleChange {
            name: Some("auditors".into()),
            ..RoleChange::default()
        };
        let error = hub
            .auth
            .update_role(&adm, RoleKind::Server, "log-auditors", 1, rename)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::RoleInUse);
        assert!(error.message.contains("`corp`"), "{}", error.message);
        // A change that keeps the name is fine, and so is any other role.
        let edit = RoleChange {
            description: Some("Reads logs.".into()),
            ..RoleChange::default()
        };
        hub.auth
            .update_role(&adm, RoleKind::Server, "log-auditors", 1, edit)
            .await
            .unwrap();
        hub.auth
            .delete_role(&adm, RoleKind::Server, "other-auditors", None, None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_space_is_opened_to_every_account_only_by_one_who_may_give_the_viewer_role() {
        let hub = hub().await;
        let adm = admin(&hub).await;
        let boss = hub.user("boss", ServerRole::Publisher).await;
        let alice = hub.user("alice", ServerRole::Publisher).await;
        let space = hub.space("sales", &boss, Visibility::Private).await;
        // A role that holds the access and deploy permissions but not
        // what the viewer role holds (it reads no runs).
        let made = hub
            .auth
            .create_role(
                &adm,
                new_role(
                    RoleKind::Space,
                    "access-keeper",
                    &["space.open", "space.access.manage", "space.deploy"],
                ),
            )
            .await
            .unwrap();
        let role = SpaceRole::parse(&made.key).unwrap();
        hub.grant(&space, RulePrincipal::User(alice.id), role).await;
        let actor = hub.principal(&alice).await;
        let current: Vec<_> = hub
            .store
            .list_access_rules(space.id)
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.principal, r.role))
            .collect();
        for visibility in [Visibility::AllUsers, Visibility::Public] {
            let error = hub
                .auth
                .set_access(&actor, space.id, space.revision, visibility, &current, &[])
                .await
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::RoleNotHeld, "{visibility:?}");
        }
        // The owner holds everything the viewer role holds.
        let owner = hub.principal(&boss).await;
        let opened = hub
            .auth
            .set_access(
                &owner,
                space.id,
                space.revision,
                Visibility::AllUsers,
                &current,
                &[],
            )
            .await
            .unwrap();
        // Closing it again is the removal of that grant, checked the same
        // way; while it is open everyone holds the viewer role here.
        hub.auth
            .set_access(
                &owner,
                space.id,
                opened.revision,
                Visibility::Private,
                &current,
                &[],
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_space_role_that_reaches_every_space_cannot_be_edited_to_hold_more_than_reads() {
        let hub = hub().await;
        let adm = admin(&hub).await;
        hub.auth
            .create_role(&adm, new_role(RoleKind::Space, "log-reader", LOG_READER))
            .await
            .unwrap();
        let mut auditor = new_role(RoleKind::Server, "auditor", &[]);
        auditor.every_space = Some("log-reader".to_owned());
        hub.auth.create_role(&adm, auditor).await.unwrap();
        let mut more: Vec<String> = LOG_READER.iter().map(|p| (*p).to_owned()).collect();
        more.push("space.deploy".to_owned());
        let error = hub
            .auth
            .update_role(
                &adm,
                RoleKind::Space,
                "log-reader",
                1,
                RoleChange {
                    permissions: Some(more.clone()),
                    ..RoleChange::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::RoleInvalid, "{error}");
        assert!(error.message.contains("`auditor`"), "{}", error.message);
        // Nothing changed, and an edit that stays within reads is fine.
        let unchanged = hub
            .store
            .role_by_name(RoleKind::Space, "log-reader")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.revision, 1);
        let fewer: Vec<String> = LOG_READER[..2].iter().map(|p| (*p).to_owned()).collect();
        hub.auth
            .update_role(
                &adm,
                RoleKind::Space,
                "log-reader",
                1,
                RoleChange {
                    permissions: Some(fewer),
                    ..RoleChange::default()
                },
            )
            .await
            .unwrap();
        // A role no server role reaches every space with may hold more.
        hub.auth
            .create_role(&adm, new_role(RoleKind::Space, "deployer", &["space.open"]))
            .await
            .unwrap();
        hub.auth
            .update_role(
                &adm,
                RoleKind::Space,
                "deployer",
                1,
                RoleChange {
                    permissions: Some(more),
                    ..RoleChange::default()
                },
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_refusals_held_back_by_the_cap_are_counted_in_the_next_window() {
        let hub = hub().await;
        let adm = admin(&hub).await;
        let boss = hub.user("boss", ServerRole::Publisher).await;
        let alice = hub.user("alice", ServerRole::Publisher).await;
        let space = hub.space("sales", &boss, Visibility::Private).await;
        let made = hub
            .auth
            .create_role(
                &adm,
                new_role(
                    RoleKind::Space,
                    "access-keeper",
                    &["space.open", "space.access.manage", "space.deploy"],
                ),
            )
            .await
            .unwrap();
        hub.grant(
            &space,
            RulePrincipal::User(alice.id),
            SpaceRole::parse(&made.key).unwrap(),
        )
        .await;
        let actor = hub.principal(&alice).await;
        let refuse = || {
            hub.auth.set_access(
                &actor,
                space.id,
                space.revision,
                Visibility::Public,
                &[],
                &[],
            )
        };
        for _ in 0..3 {
            refuse().await.unwrap_err();
        }
        assert_eq!(hub.events.count("role.denied"), 1);
        assert_eq!(hub.events.count("role.denied_suppressed"), 0);
        hub.clock.advance(61_000);
        refuse().await.unwrap_err();
        assert_eq!(hub.events.count("role.denied"), 2);
        let held_back = hub.events.details("role.denied_suppressed");
        assert_eq!(held_back.len(), 1, "{held_back:?}");
        assert_eq!(held_back[0]["count"], 2);
        assert_eq!(held_back[0]["actor"], alice.id.to_string());
    }

    #[tokio::test]
    async fn a_put_that_changes_nothing_still_checks_the_revision() {
        let hub = hub().await;
        let adm = admin(&hub).await;
        let member = hub.user("ops-member", ServerRole::Viewer).await;
        let group = hub.group("ops-team", &[&member]).await;
        let members = [member.id];
        let same = |revision| {
            hub.auth
                .update_group_with_role(&adm, group.id, revision, "ops-team", &members, None)
        };
        let error = same(group.revision + 5).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::ConflictRevision, "{error}");
        // The revision as read is answered as it was, and not moved.
        let kept = same(group.revision).await.unwrap();
        assert_eq!(kept.revision, group.revision);
    }

    #[tokio::test]
    async fn a_group_changed_with_its_role_moves_one_revision_at_a_time() {
        let hub = hub().await;
        let adm = admin(&hub).await;
        hub.auth
            .create_role(&adm, new_role(RoleKind::Server, "ops", &[]))
            .await
            .unwrap();
        let adm = hub
            .principal(&hub.user("adm2", ServerRole::Admin).await)
            .await;
        let one = hub.user("ops-one", ServerRole::Viewer).await;
        let two = hub.user("ops-two", ServerRole::Viewer).await;
        let group = hub.group("ops-team", &[&one]).await;
        // Members and role in one request: both are written, and the
        // answer carries the revision the last write made.
        let changed = hub
            .auth
            .update_group_with_role(
                &adm,
                group.id,
                group.revision,
                "ops-team",
                &[one.id, two.id],
                Some(Some("ops")),
            )
            .await
            .unwrap();
        let stored = hub.store.group(group.id).await.unwrap().unwrap();
        assert_eq!(changed.revision, stored.revision);
        assert!(stored.revision > group.revision);
        assert_eq!(
            hub.store.list_group_members(group.id).await.unwrap().len(),
            2
        );
        assert!(
            hub.auth
                .group_role_differs(group.id, Some("ops"))
                .await
                .is_ok_and(|d| !d)
        );
    }

    /// A group's row, members and role are one write: a member that is no
    /// account leaves the name, the role and the revision as they were, and
    /// no half-made group behind.
    #[tokio::test]
    async fn a_group_write_that_fails_at_a_member_writes_nothing() {
        let hub = hub().await;
        let adm = admin(&hub).await;
        hub.auth
            .create_role(&adm, new_role(RoleKind::Server, "ops", &[]))
            .await
            .unwrap();
        let adm = hub
            .principal(&hub.user("adm2", ServerRole::Admin).await)
            .await;
        let one = hub.user("ops-one", ServerRole::Viewer).await;
        let group = hub.group("ops-team", &[&one]).await;
        let strangers = [one.id, openseat_types::id::UserId::new()];
        for role in [None, Some(Some("ops"))] {
            hub.auth
                .update_group_with_role(&adm, group.id, group.revision, "renamed", &strangers, role)
                .await
                .unwrap_err();
            let stored = hub.store.group(group.id).await.unwrap().unwrap();
            assert_eq!(stored, group, "{role:?}");
            assert!(!hub.auth.group_role_differs(group.id, None).await.unwrap());
        }
        for role in [None, Some("ops")] {
            hub.auth
                .create_group_with_role(&adm, "second", &strangers, role)
                .await
                .unwrap_err();
            assert_eq!(hub.store.group_by_name("second").await.unwrap(), None);
        }
        assert_eq!(hub.events.count("group.created"), 0);
        assert_eq!(hub.events.count("group.deleted"), 0);
        // Made and changed with a role: one revision each.
        let made = hub
            .auth
            .create_group_with_role(&adm, "second", &[one.id], Some("ops"))
            .await
            .unwrap();
        assert_eq!(made.revision, 1);
        assert!(
            !hub.auth
                .group_role_differs(made.id, Some("ops"))
                .await
                .unwrap()
        );
        let changed = hub
            .auth
            .update_group_with_role(&adm, made.id, 1, "third", &[], Some(None))
            .await
            .unwrap();
        assert_eq!(changed.revision, 2);
        assert_eq!(
            hub.store.group(made.id).await.unwrap(),
            Some(changed.clone())
        );
        assert!(!hub.auth.group_role_differs(made.id, None).await.unwrap());
        assert_eq!(hub.events.count("group.role_changed"), 2);
    }

    #[tokio::test]
    async fn a_replacement_is_held_to_the_rules_of_giving_a_role() {
        let hub = hub().await;
        let adm = admin(&hub).await;
        hub.auth
            .create_role(&adm, new_role(RoleKind::Server, "ops", &[]))
            .await
            .unwrap();
        hub.auth
            .create_role(&adm, new_role(RoleKind::Server, "other-ops", &[]))
            .await
            .unwrap();
        // A principal made after the role, so that its snapshot holds it.
        let adm = hub
            .principal(&hub.user("adm2", ServerRole::Admin).await)
            .await;
        let member = hub.user("ops-member", ServerRole::Viewer).await;
        let group = hub.group("ops-team", &[&member]).await;
        hub.auth
            .set_group_role(&adm, group.id, group.revision, Some("ops"))
            .await
            .unwrap();
        // Groups hold `admin` only while the configuration says so: moving
        // a group there by a delete is refused as setting it is.
        let error = hub
            .auth
            .delete_role(&adm, RoleKind::Server, "ops", None, Some("admin"))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::RoleInvalid, "{error}");
        assert!(
            hub.store
                .role_by_name(RoleKind::Server, "ops")
                .await
                .unwrap()
                .is_some()
        );
        // While an older node runs, holders are not moved to another role.
        let node = hub.member_of_release(ROLES_SERIAL - 1).await;
        let error = hub
            .auth
            .delete_role(&adm, RoleKind::Server, "ops", None, Some("other-ops"))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::RoleClusterMixed, "{error}");
        assert!(hub.store.leave_member(&node, false).await.unwrap());
        hub.auth
            .delete_role(&adm, RoleKind::Server, "ops", None, Some("other-ops"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn only_an_administrator_manages_roles_and_never_while_an_older_member_is_live() {
        let hub = hub().await;
        let plain = hub.user("pub-plain", ServerRole::Publisher).await;
        let plain = hub.principal(&plain).await;
        let error = hub
            .auth
            .create_role(&plain, new_role(RoleKind::Space, "x", &["space.open"]))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::AuthForbidden);
        assert!(error.to_string().contains("server.roles.manage"), "{error}");

        let adm = admin(&hub).await;
        let mut scoped = adm.clone();
        scoped.scopes = Some(vec![TokenScope::Read.into(), TokenScope::RUN.into()]);
        let error = hub
            .auth
            .create_role(&scoped, new_role(RoleKind::Space, "x", &["space.open"]))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::AuthForbidden);

        let made = hub
            .auth
            .create_role(&adm, new_role(RoleKind::Space, "doomed", &["space.open"]))
            .await
            .unwrap();
        let node = hub.member_of_release(ROLES_SERIAL - 1).await;
        let error = hub
            .auth
            .create_role(&adm, new_role(RoleKind::Space, "x", &["space.open"]))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::RoleClusterMixed);
        assert!(error.to_string().contains("node `old-node`"), "{error}");
        let error = hub
            .auth
            .update_role(
                &adm,
                RoleKind::Space,
                "doomed",
                made.revision,
                RoleChange {
                    description: Some("y".into()),
                    ..RoleChange::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::RoleClusterMixed);
        // A delete is allowed.
        hub.auth
            .delete_role(&adm, RoleKind::Space, "doomed", None, None)
            .await
            .unwrap();
        // The member ended: a create is allowed.
        assert!(hub.store.leave_member(&node, false).await.unwrap());
        hub.auth
            .create_role(&adm, new_role(RoleKind::Space, "x", &["space.open"]))
            .await
            .unwrap();
    }
}
