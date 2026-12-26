//! Making and changing galaxy roles (galaxies design, GX-8 and GX-15). A
//! galaxy role is defined for the whole Hub, so only an administrator makes
//! one that gives more than `galaxy.open`, or changes one so that a holder in
//! some galaxy may hold more (DL-9, DL-11).

use crate::admin::{at_revision, not_found, require};
use crate::permissions::GalaxyRoleEntry;
use crate::roles::{check_role_texts, invalid, locked, names, of_key, parse_permissions, seeded};
use crate::{Auth, PlannedChange, Principal, db};
use openseat_store::model::{RolePerms, RoleRow};
use openseat_store::repo::Store;
use openseat_types::permissions::{Class, Perm, PermSet, RoleKind};
use openseat_types::release::GALAXIES_SERIAL;
use openseat_types::{Error, ErrorCode, Result};
use serde_json::json;

const GALAXY: RoleKind = RoleKind::Galaxy;

/// A galaxy role to make. Names, not keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewGalaxyRole {
    pub name: String,
    pub description: String,
    pub permissions: Vec<String>,
    /// The space role its holders have in every space of the galaxy.
    pub space_role: Option<String>,
}

/// A partial change to a galaxy role: a field that is `None` is kept.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GalaxyRoleChange {
    pub name: Option<String>,
    pub description: Option<String>,
    pub permissions: Option<Vec<String>>,
    /// `Some(None)` clears the space role.
    pub space_role: Option<Option<String>>,
}

/// What a galaxy role holds, and what its space role gives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GalaxySets {
    permissions: PermSet,
    space: PermSet,
}

impl GalaxySets {
    pub(crate) fn of(entry: &GalaxyRoleEntry) -> GalaxySets {
        GalaxySets {
            permissions: entry.perms,
            space: entry.space_perms,
        }
    }

    /// Whether some holder may hold more with `after` in place of this: a
    /// permission more, or a smaller space role beside permissions that
    /// change something. Those count only where the holder's reach covers
    /// the whole space role (GX-14), so a smaller one switches on what a
    /// reach held back (DL-11).
    pub(crate) fn widens_to(self, after: GalaxySets) -> bool {
        let more =
            after.permissions.difference(self.permissions) | after.space.difference(self.space);
        let covered_by_more = !self.space.difference(after.space).is_empty();
        !more.is_empty() || (covered_by_more && changes(after.permissions))
    }
}

/// Whether the set has a permission that a reach can hold back.
pub(crate) fn changes(permissions: PermSet) -> bool {
    !permissions.of_class(Class::Change).is_empty()
}

pub(crate) fn lost_space_role(role: &str) -> Error {
    invalid(format!(
        "The space role of the galaxy role `{role}` does not exist any more, so the role gives \
         nothing. Give it another space role, or none, first."
    ))
}

impl<S: Store + Clone + 'static> Auth<S> {
    /// The sets of a stored galaxy role; `None` when its space role is in no
    /// row, and nobody can say what it gives.
    pub(crate) async fn galaxy_sets(&self, role: &RoleRow) -> Result<Option<GalaxySets>> {
        let space = match role.space_role.as_deref() {
            None => PermSet::EMPTY,
            Some(key) => {
                let row = self.inner.store.role(RoleKind::Space, key).await;
                match row.map_err(db)? {
                    None => return Ok(None),
                    Some(row) => row.permissions.set(RoleKind::Space),
                }
            }
        };
        Ok(Some(GalaxySets {
            permissions: role.permissions.set(GALAXY),
            space,
        }))
    }

    /// Refuses to make `after` of `before` where that widens it, unless the
    /// credential is an administrator's (DL-9). `before` is `None` for a role
    /// that gives nothing because its space role is gone.
    pub(crate) fn require_widen_galaxy_role(
        &self,
        actor: &Principal,
        act: &str,
        name: &str,
        before: Option<GalaxySets>,
        after: GalaxySets,
    ) -> Result<()> {
        if !before.unwrap_or_default().widens_to(after) {
            return Ok(());
        }
        self.require_admin_for(
            actor,
            act,
            name,
            "A galaxy role counts in every galaxy, and with this its holders could hold more \
             there",
        )
    }

    /// Refuses, unless the credential is an administrator's: `why` says what
    /// the act may switch on.
    pub(crate) fn require_admin_for(
        &self,
        actor: &Principal,
        act: &str,
        name: &str,
        why: &str,
    ) -> Result<()> {
        if actor.giving_power().admin {
            return Ok(());
        }
        Err(self.denied(
            actor,
            act,
            name,
            "admin",
            ErrorCode::RoleNotHeld,
            format!(
                "{why}: only an administrator's sign-in, or a token of an administrator with \
                 the scope `admin`, can do this."
            ),
        ))
    }

    /// An older member cannot read a galaxy role (AC-27).
    async fn require_galaxy_roles_readable_everywhere(&self, actor: &Principal) -> Result<()> {
        self.require_serial_everywhere(
            actor,
            GALAXIES_SERIAL,
            "galaxy roles",
            ErrorCode::RoleClusterMixed,
        )
        .await
    }

    /// The key of the space role of this name.
    async fn space_role_named(&self, name: Option<&str>) -> Result<Option<String>> {
        Ok(match name {
            None => None,
            Some(name) => Some(self.space_role_key(name).await?.key),
        })
    }

    /// Whether the galaxy role could be made: every refusal of
    /// [`Auth::create_galaxy_role`], and nothing written. Answers the role
    /// as it would be, with a key that is not given to anything yet.
    pub async fn check_galaxy_role_create(
        &self,
        actor: &Principal,
        new: &NewGalaxyRole,
    ) -> Result<RoleRow> {
        const ACT: &str = "role.create";
        require(actor, Perm::ServerRolesManage)?;
        self.require_galaxy_roles_readable_everywhere(actor).await?;
        check_role_texts(Some(&new.name), Some(&new.description))?;
        let permissions = opens_a_galaxy(parse_permissions(GALAXY, &new.permissions)?)?;
        let space_role = self.space_role_named(new.space_role.as_deref()).await?;
        let row = self.new_role_row(GALAXY, &new.name, &new.description, permissions);
        let row = RoleRow { space_role, ..row };
        let gives = self.galaxy_sets(&row).await?;
        let gives = gives.ok_or_else(|| lost_space_role(&new.name))?;
        // Who holds `server.roles.manage` alone makes one that opens the
        // galaxy and gives nothing in its spaces.
        let opens = GalaxySets {
            permissions: PermSet::of(&[Perm::GalaxyOpen]),
            space: PermSet::EMPTY,
        };
        self.require_widen_galaxy_role(actor, ACT, &new.name, Some(opens), gives)?;
        // The store asks both again, in the step that writes.
        self.require_free_name(GALAXY, &new.name).await?;
        self.require_room_for(GALAXY).await?;
        Ok(row)
    }

    /// Makes a galaxy role.
    pub async fn create_galaxy_role(
        &self,
        actor: &Principal,
        new: NewGalaxyRole,
    ) -> Result<RoleRow> {
        let row = self.check_galaxy_role_create(actor, &new).await?;
        self.write_new_role(actor, row).await
    }

    /// Whether the change could be made to the galaxy role at `revision`:
    /// every refusal of [`Auth::update_galaxy_role`], and nothing written.
    /// Answers the role as it is and as the change would leave it.
    pub async fn check_galaxy_role_update(
        &self,
        actor: &Principal,
        name: &str,
        revision: i64,
        change: &GalaxyRoleChange,
    ) -> Result<PlannedChange> {
        require(actor, Perm::ServerRolesManage)?;
        self.require_galaxy_roles_readable_everywhere(actor).await?;
        let old = self.inner.store.role_by_name(GALAXY, name).await;
        let Some(old) = old.map_err(db)? else {
            return Err(not_found("role with this name"));
        };
        at_revision(old.revision, revision)?;
        if old.locked {
            return Err(locked(&old));
        }
        let renamed = change.name.as_deref().filter(|n| *n != old.name);
        if old.seeded && renamed.is_some() {
            return Err(seeded(&old, "renamed"));
        }
        check_role_texts(renamed, change.description.as_deref())?;
        let mut row = old.clone();
        if let Some(given) = &change.permissions {
            let permissions = opens_a_galaxy(parse_permissions(GALAXY, given)?)?;
            row.permissions = RolePerms::Set(permissions);
        }
        if let Some(given) = &change.space_role {
            row.space_role = self.space_role_named(given.as_deref()).await?;
        }
        let before = self.galaxy_sets(&old).await?;
        let after = self.galaxy_sets(&row).await?;
        let after = after.ok_or_else(|| lost_space_role(&old.name))?;
        self.require_widen_galaxy_role(actor, "role.update", &old.name, before, after)?;
        if let Some(name) = renamed {
            self.require_free_name(GALAXY, name).await?;
            row.name = name.to_owned();
        }
        if let Some(text) = &change.description {
            row.description = text.clone();
        }
        Ok(PlannedChange {
            was: old,
            becomes: row,
        })
    }

    /// Changes a galaxy role. `revision` is the revision the caller read,
    /// and `key`, where the caller read it too, that of the role: one made
    /// again under the name is another (`conflict.revision`).
    pub async fn update_galaxy_role(
        &self,
        actor: &Principal,
        name: &str,
        key: Option<&str>,
        revision: i64,
        change: GalaxyRoleChange,
    ) -> Result<RoleRow> {
        let PlannedChange { was, becomes } = self
            .check_galaxy_role_update(actor, name, revision, &change)
            .await?;
        of_key(&was, key)?;
        let row = RoleRow {
            updated_at: self.now(),
            ..becomes
        };
        let store = &self.inner.store;
        let written = store.update_role(&row).await.map_err(db)?;
        // The change is written: the roles first, then what only the event
        // needs, which is left out where it cannot be read.
        let loaded = self.roles_changed(written.access_revision).await;
        let held = store.role_use(GALAXY, &row.key).await.ok();
        let (old, new) = (was.permissions.set(GALAXY), row.permissions.set(GALAXY));
        self.record(self.event_by("role.updated", actor).detail(json!({
            "kind": "galaxy",
            "key": row.key,
            "name": { "old": was.name, "new": row.name },
            "permissions": {
                "added": names(new.difference(old)),
                "removed": names(old.difference(new)),
            },
            "space_role": {
                "old": self.role_name_of(&was.space_role).await,
                "new": self.role_name_of(&row.space_role).await,
            },
            "holders": held.map(|h| json!({ "members": h.members, "galaxies": h.galaxies })),
        })));
        loaded?;
        Ok(RoleRow {
            revision: written.revision,
            ..row
        })
    }
}

/// Every galaxy role holds `galaxy.open` (galaxies design, §2).
fn opens_a_galaxy(permissions: PermSet) -> Result<PermSet> {
    if permissions.contains(Perm::GalaxyOpen) {
        Ok(permissions)
    } else {
        Err(invalid(
            "A galaxy role must hold `galaxy.open`: a member who cannot open the galaxy holds \
             nothing in it.",
        ))
    }
}
