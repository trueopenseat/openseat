//! The evaluation of the roles design, section 3, over a snapshot of the
//! roles, and the watch that keeps a node's snapshot up to date (section 7).
//!
//! The evaluation is pure: it takes the snapshot, the account's roles and
//! groups, and the space's rules. Nothing here reads the database except
//! [`RoleWatch`], which reads through a [`RoleSource`].

use crate::access::{self, SpaceAccess, Subject};
use openseat_store::model::{
    AccessRule, Millis, Owner, Principal as RulePrincipal, RoleRow, ServerRole, SpaceRole,
    note_unknown_role,
};
use openseat_store::repo::{RoleRepo, Store, StoreError, StoreResult};
use openseat_types::id::{GalaxyId, GroupId, UserId};
use openseat_types::permissions::{Class, Kind, Perm, PermSet, Reach, RoleKind, SEEDED};
use openseat_types::project::Visibility;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, RwLock};
use std::time::Duration;

/// How often each node reads the access revision (section 7).
pub const ROLE_POLL: Duration = Duration::from_secs(2);

/// The three permissions every enabled account holds.
const ACCOUNT: PermSet = PermSet::of(&[Perm::AccountRead, Perm::AccountEdit, Perm::AccountTokens]);

/// A server role in a snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerRoleEntry {
    pub key: String,
    pub name: String,
    /// Server permissions only.
    pub perms: PermSet,
    /// The space permissions the role may use: resolved from `reach_key`.
    pub reach: PermSet,
    /// The space permissions the role gives in every space: resolved from
    /// `every_space_key`.
    pub every_space: PermSet,
    /// `*`, or the key of a space role.
    pub reach_key: String,
    pub every_space_key: Option<String>,
    pub locked: bool,
    pub seeded: bool,
    pub revision: i64,
}

/// A space role in a snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceRoleEntry {
    pub key: String,
    pub name: String,
    pub perms: PermSet,
    pub locked: bool,
    pub seeded: bool,
    pub revision: i64,
}

/// A galaxy role in a snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GalaxyRoleEntry {
    pub key: String,
    pub name: String,
    /// Galaxy permissions only.
    pub perms: PermSet,
    /// The key of its space role, which its holders have in every space of
    /// the galaxy.
    pub space_role: Option<String>,
    /// The set of that role; empty without one.
    pub space_perms: PermSet,
    pub locked: bool,
}

/// The galaxy roles of one account, its own and its groups', as keys.
pub type HeldGalaxies = BTreeMap<GalaxyId, Vec<String>>;

/// The roles by galaxy, from what the store answers for an account.
pub fn held_galaxies(roles: Vec<(GalaxyId, String)>) -> Arc<HeldGalaxies> {
    let mut held = HeldGalaxies::new();
    for (galaxy, key) in roles {
        let keys = held.entry(galaxy).or_default();
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    Arc::new(held)
}

/// A role as the snapshot is built from it, whether it came from a row or
/// from the seeded list.
struct RoleData {
    kind: RoleKind,
    key: String,
    name: String,
    perms: PermSet,
    reach: Option<String>,
    every_space: Option<String>,
    space_role: Option<String>,
    locked: bool,
    seeded: bool,
    revision: i64,
}

/// Every role, every group's server role and the access revision, as one
/// value that is swapped whole. A request keeps the snapshot it started
/// with. This is the `Catalogue` of the design, named so that it is not
/// taken for the permission catalogue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleSnapshot {
    revision: i64,
    server: BTreeMap<String, ServerRoleEntry>,
    space: BTreeMap<String, SpaceRoleEntry>,
    galaxy: BTreeMap<String, GalaxyRoleEntry>,
    groups: BTreeMap<GroupId, String>,
    admin_by_group: bool,
}

/// The sets a token's role entries give, read at the request.
impl openseat_types::permissions::RoleSets for RoleSnapshot {
    fn space_role_set(&self, key: &str) -> Option<PermSet> {
        self.space(key).map(|role| role.perms)
    }

    fn server_role_set(&self, key: &str) -> Option<(PermSet, PermSet)> {
        self.server(key).map(|role| (role.perms, role.every_space))
    }
}

/// The access revision of a new database: one from the migration that made
/// the server and space roles, and one from the galaxy roles.
const NEW_DATABASE: i64 = 2;

static SEEDED_SNAPSHOT: LazyLock<Arc<RoleSnapshot>> = LazyLock::new(|| {
    let data = SEEDED.iter().map(|role| RoleData {
        kind: role.kind,
        key: role.key.to_owned(),
        name: role.key.to_owned(),
        perms: role.perms,
        reach: role.reach.map(|r| match r {
            Reach::All => "*".to_owned(),
            Reach::Role(key) => key.to_owned(),
        }),
        every_space: role.every_space.map(str::to_owned),
        space_role: role.space_role.map(str::to_owned),
        locked: role.locked,
        seeded: true,
        revision: 1,
    });
    Arc::new(RoleSnapshot::build(
        data,
        BTreeMap::new(),
        NEW_DATABASE,
        false,
    ))
});

impl RoleSnapshot {
    /// The seeded roles of the three kinds at the access revision of a new
    /// database, no group role. One shared value.
    pub fn seeded() -> Arc<RoleSnapshot> {
        Arc::clone(&SEEDED_SNAPSHOT)
    }

    /// The snapshot of the rows the store holds. A `RolePerms::All` is the
    /// whole set of the role's kind. A reach or every-space key that names
    /// no space role gives the empty set and is noted.
    pub fn from_rows(
        rows: &[RoleRow],
        group_roles: &[(GroupId, String)],
        revision: i64,
        admin_by_group: bool,
    ) -> RoleSnapshot {
        let data = rows.iter().map(|row| RoleData {
            kind: row.kind,
            key: row.key.clone(),
            name: row.name.clone(),
            perms: row.permissions.set(row.kind),
            reach: row.reach.clone(),
            every_space: row.every_space.clone(),
            space_role: row.space_role.clone(),
            locked: row.locked,
            seeded: row.seeded,
            revision: row.revision,
        });
        let groups = group_roles.iter().cloned().collect();
        RoleSnapshot::build(data, groups, revision, admin_by_group)
    }

    fn build(
        data: impl Iterator<Item = RoleData>,
        groups: BTreeMap<GroupId, String>,
        revision: i64,
        admin_by_group: bool,
    ) -> RoleSnapshot {
        let data: Vec<RoleData> = data.collect();
        let mut space = BTreeMap::new();
        for role in data.iter().filter(|r| r.kind == RoleKind::Space) {
            space.insert(
                role.key.clone(),
                SpaceRoleEntry {
                    key: role.key.clone(),
                    name: role.name.clone(),
                    perms: role.perms,
                    locked: role.locked,
                    seeded: role.seeded,
                    revision: role.revision,
                },
            );
        }
        let resolve = |key: &str| -> PermSet {
            match space.get(key) {
                Some(entry) => entry.perms,
                None => {
                    note_unknown_role("space", key);
                    PermSet::EMPTY
                }
            }
        };
        let mut server = BTreeMap::new();
        for role in data.iter().filter(|r| r.kind == RoleKind::Server) {
            let reach_key = role.reach.clone().unwrap_or_default();
            let reach = match reach_key.as_str() {
                "*" => PermSet::kind(Kind::Space),
                "" => PermSet::EMPTY,
                key => resolve(key),
            };
            // AC-12: only `admin` may reach every space with more than
            // read permissions. A role held in the rows that holds more
            // (an edit that an older release let through) gives its
            // read permissions only.
            let every_space = role.every_space.as_deref().map_or(PermSet::EMPTY, &resolve);
            let every_space = if role.key == "admin" {
                every_space
            } else {
                every_space.intersection(PermSet::all().of_class(Class::Read))
            };
            server.insert(
                role.key.clone(),
                ServerRoleEntry {
                    key: role.key.clone(),
                    name: role.name.clone(),
                    perms: role.perms.intersection(PermSet::kind(Kind::Server)),
                    reach,
                    every_space,
                    reach_key,
                    every_space_key: role.every_space.clone(),
                    locked: role.locked,
                    seeded: role.seeded,
                    revision: role.revision,
                },
            );
        }
        let mut galaxy = BTreeMap::new();
        for role in data.iter().filter(|r| r.kind == RoleKind::Galaxy) {
            // Without the set of its space role nobody can say what the
            // role gives, nor whether a reach covers it (GX-14): it is left
            // out, as a key in no row is.
            let space_perms = match role.space_role.as_deref() {
                None => PermSet::EMPTY,
                Some(key) => match space.get(key) {
                    Some(entry) => entry.perms,
                    None => {
                        note_unknown_role("space", key);
                        continue;
                    }
                },
            };
            galaxy.insert(
                role.key.clone(),
                GalaxyRoleEntry {
                    key: role.key.clone(),
                    name: role.name.clone(),
                    perms: role.perms.intersection(PermSet::kind(Kind::Galaxy)),
                    space_role: role.space_role.clone(),
                    space_perms,
                    locked: role.locked,
                },
            );
        }
        RoleSnapshot {
            revision,
            server,
            space,
            galaxy,
            groups,
            admin_by_group,
        }
    }

    /// The access revision the snapshot was read at.
    pub fn revision(&self) -> i64 {
        self.revision
    }

    pub fn server(&self, key: &str) -> Option<&ServerRoleEntry> {
        self.server.get(key)
    }

    pub fn space(&self, key: &str) -> Option<&SpaceRoleEntry> {
        self.space.get(key)
    }

    pub fn galaxy(&self, key: &str) -> Option<&GalaxyRoleEntry> {
        self.galaxy.get(key)
    }

    pub fn server_by_name(&self, name: &str) -> Option<&ServerRoleEntry> {
        self.server.values().find(|entry| entry.name == name)
    }

    pub fn space_by_name(&self, name: &str) -> Option<&SpaceRoleEntry> {
        self.space.values().find(|entry| entry.name == name)
    }

    pub fn galaxy_by_name(&self, name: &str) -> Option<&GalaxyRoleEntry> {
        self.galaxy.values().find(|entry| entry.name == name)
    }

    /// How many roles of the kind there are, the seeded ones included.
    pub(crate) fn count(&self, kind: RoleKind) -> usize {
        match kind {
            RoleKind::Server => self.server.len(),
            RoleKind::Space => self.space.len(),
            RoleKind::Galaxy => self.galaxy.len(),
        }
    }

    /// Whether a group's `admin` role counts (`auth.groups_may_hold_admin`).
    pub fn admin_by_group(&self) -> bool {
        self.admin_by_group
    }

    /// The server roles, by name.
    pub fn server_roles(&self) -> impl Iterator<Item = &ServerRoleEntry> {
        let mut all: Vec<&ServerRoleEntry> = self.server.values().collect();
        all.sort_by(|a, b| a.name.cmp(&b.name));
        all.into_iter()
    }

    /// The space roles, by name.
    pub fn space_roles(&self) -> impl Iterator<Item = &SpaceRoleEntry> {
        let mut all: Vec<&SpaceRoleEntry> = self.space.values().collect();
        all.sort_by(|a, b| a.name.cmp(&b.name));
        all.into_iter()
    }

    /// The server role a group holds, if it holds one and the snapshot has
    /// the role.
    pub fn group_role(&self, group: GroupId) -> Option<&ServerRoleEntry> {
        self.groups.get(&group).and_then(|key| self.server.get(key))
    }

    /// Steps 1 to 4 of section 3. A group whose role is `admin` counts only
    /// when the snapshot allows it (fail closed). The account permissions
    /// are always held.
    pub fn power(&self, role: ServerRole, groups: &[GroupId]) -> Power {
        let direct = server_key(role).and_then(|key| self.server.get(&*key));
        let by_group = groups
            .iter()
            .filter_map(|group| self.group_role(*group))
            .filter(|entry| self.admin_by_group || !is_admin(entry));
        let mut power = Power {
            server: ACCOUNT,
            ..Power::default()
        };
        for entry in direct.into_iter().chain(by_group) {
            power.server = power.server | entry.perms;
            power.reach = power.reach | entry.reach;
            power.every_space = power.every_space | entry.every_space;
            power.admin |= is_admin(entry);
        }
        power
    }

    /// The galaxy roles of `galaxies` in the galaxy that this snapshot has
    /// (step 4a of the galaxies design). A key in no row gives nothing.
    fn roles_in<'a>(
        &'a self,
        galaxies: &'a HeldGalaxies,
        galaxy: GalaxyId,
    ) -> impl Iterator<Item = &'a GalaxyRoleEntry> {
        galaxies
            .get(&galaxy)
            .into_iter()
            .flatten()
            .filter_map(|key| self.galaxy.get(key))
    }

    /// Whether an account with these roles counts as a member of the galaxy:
    /// it has a role there that the snapshot has. The galaxy-bound rules
    /// that name it, or a group of it, count from then on (GX-16).
    pub(crate) fn is_member(&self, galaxies: &HeldGalaxies, galaxy: GalaxyId) -> bool {
        self.roles_in(galaxies, galaxy).next().is_some()
    }

    /// Whether the snapshot has every galaxy role of `galaxies`. One made on
    /// another node a moment ago is not in it, nor is one whose space role
    /// is in no row: nobody can say what it gives.
    pub(crate) fn knows_galaxy_roles(&self, galaxies: &HeldGalaxies) -> bool {
        galaxies
            .values()
            .flatten()
            .all(|key| self.galaxy.contains_key(key))
    }

    /// Step 4a of the galaxies design: the galaxy permissions an account
    /// with this power holds in the galaxy. What its roles there change
    /// counts only where its reach covers the whole space role, and
    /// creating a space only where it also covers the role a creator
    /// receives (GX-14).
    pub(crate) fn galaxy_set(
        &self,
        power: &Power,
        galaxies: &HeldGalaxies,
        galaxy: GalaxyId,
    ) -> PermSet {
        let creates = self
            .space
            .get("collaborator")
            .is_some_and(|role| power.reach.is_superset(role.perms));
        self.roles_in(galaxies, galaxy)
            .map(|role| {
                let held = if power.reach.is_superset(role.space_perms) {
                    role.perms
                } else {
                    role.perms.of_class(Class::Read)
                };
                if creates {
                    held
                } else {
                    held.without(Perm::GalaxySpacesCreate)
                }
            })
            .fold(power.every_galaxy(), |all, held| all | held)
    }

    /// The union of the space roles of the account's roles in the galaxy.
    /// Not yet bounded by reach.
    pub(crate) fn galaxy_space_set(&self, galaxies: &HeldGalaxies, galaxy: GalaxyId) -> PermSet {
        self.roles_in(galaxies, galaxy)
            .fold(PermSet::EMPTY, |all, role| all | role.space_perms)
    }

    /// Step 5 of section 3: what the account is granted in the space, by
    /// ownership or by its roles in the space's galaxy, by the rules that
    /// name it or one of its groups, and by visibility. Not yet bounded by
    /// reach.
    pub(crate) fn granted(
        &self,
        user: UserId,
        groups: &[GroupId],
        galaxies: &HeldGalaxies,
        space: &SpaceAccess<'_>,
    ) -> PermSet {
        let mut granted = self.granted_without_visibility(user, groups, galaxies, space);
        if matches!(space.visibility, Visibility::AllUsers | Visibility::Public) {
            granted = granted | self.space_set("viewer");
        }
        granted
    }

    /// As [`RoleSnapshot::granted`], without what visibility gives: for
    /// `my_role`, which is absent when visibility alone gives access.
    pub(crate) fn granted_without_visibility(
        &self,
        user: UserId,
        groups: &[GroupId],
        galaxies: &HeldGalaxies,
        space: &SpaceAccess<'_>,
    ) -> PermSet {
        let mut granted = self.granted_by_name(user, groups, galaxies, space);
        if space.owner.is_user(user) {
            granted = granted | self.space_set("owner");
        }
        if let Owner::Galaxy(galaxy) = space.owner {
            granted = granted | self.galaxy_space_set(galaxies, galaxy);
        }
        granted
    }

    /// What the rules of the space give the account by name, directly or
    /// through a group: no ownership, no galaxy role and no visibility. For
    /// the mail lists and for `named_permissions`. A galaxy-bound rule counts
    /// only while the account has a role in the galaxy of the space (GX-16).
    pub(crate) fn granted_by_name(
        &self,
        user: UserId,
        groups: &[GroupId],
        galaxies: &HeldGalaxies,
        space: &SpaceAccess<'_>,
    ) -> PermSet {
        let member = match space.owner {
            Owner::Galaxy(galaxy) => self.is_member(galaxies, galaxy),
            Owner::User(_) | Owner::Unknown => false,
        };
        self.rules_set(user, groups, member, space.rules)
    }

    /// The sets of the rules that name `user` or one of `groups`. A
    /// galaxy-bound rule counts only when the account is a `member` of the
    /// space's galaxy.
    pub(crate) fn rules_set(
        &self,
        user: UserId,
        groups: &[GroupId],
        member: bool,
        rules: &[AccessRule],
    ) -> PermSet {
        rules
            .iter()
            .filter(|rule| member || !rule.galaxy_bound)
            .filter(|rule| match rule.principal {
                RulePrincipal::User(id) => id == user,
                RulePrincipal::Group(id) => groups.contains(&id),
            })
            .fold(PermSet::EMPTY, |all, rule| {
                all | space_key(rule.role).map_or(PermSet::EMPTY, |key| self.space_set(&key))
            })
    }

    /// What the roles give a rule that names `role`: its set in this snapshot.
    pub fn set_of_rule_role(&self, role: SpaceRole) -> PermSet {
        space_key(role).map_or(PermSet::EMPTY, |key| self.space_set(&key))
    }

    /// The set of a space role by key; empty for a key in no row.
    fn space_set(&self, key: &str) -> PermSet {
        self.space.get(key).map_or(PermSet::EMPTY, |e| e.perms)
    }
}

pub(crate) fn is_admin(entry: &ServerRoleEntry) -> bool {
    entry.seeded && entry.key == "admin"
}

/// What an account may use, by its server roles (steps 2 to 4 of section 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Power {
    pub server: PermSet,
    pub reach: PermSet,
    pub every_space: PermSet,
    /// Whether the account holds `admin`.
    pub admin: bool,
}

impl Power {
    /// Step 6 of section 3, with what a visitor holds: `(granted ∩ reach) ∪
    /// every-space`.
    pub fn in_space(&self, granted: PermSet, space: &SpaceAccess<'_>) -> PermSet {
        (granted & self.reach) | self.every_space | visitor_permissions(space)
    }

    /// The galaxy permissions held in every galaxy, without a role there:
    /// all of them by `admin`, and `galaxy.open` by
    /// `server.galaxies.manage` (GX-7).
    pub fn every_galaxy(&self) -> PermSet {
        if self.admin {
            PermSet::kind(Kind::Galaxy)
        } else if self.server.contains(Perm::ServerGalaxiesManage) {
            PermSet::of(&[Perm::GalaxyOpen])
        } else {
            PermSet::EMPTY
        }
    }

    /// The power without a fresh sign-in, for the dashboard's token
    /// (section 3, the generalised DB-25 (3)): of the server permissions,
    /// only `server.spaces.create` and the account's; no every-space role;
    /// not an administrator. Reach stays, and so do the galaxy roles, which
    /// are not part of it.
    pub fn limited(&self) -> Power {
        Power {
            server: self.server & (ACCOUNT | PermSet::of(&[Perm::ServerSpacesCreate])),
            reach: self.reach,
            every_space: PermSet::EMPTY,
            admin: false,
        }
    }

    /// Whether the account holds more than its limited power: what asks for
    /// a fresh sign-in on the dashboard.
    pub fn beyond_limited(&self) -> bool {
        *self != self.limited()
    }
}

/// Which kind of act on another account is decided (AC-45): an act on the
/// account's identity (reset its password, link an identity, make it a
/// token) lets the actor sign in as it, so it counts every space and every
/// galaxy too. Any
/// other act counts the server side alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    Identity,
    Other,
}

/// What an account holds: its power, and its permissions in each space and
/// each galaxy where it holds any.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Holdings {
    pub power: Power,
    pub spaces: BTreeMap<openseat_types::id::SpaceId, PermSet>,
    /// By galaxy, for each galaxy it has a role in: its galaxy permissions,
    /// and what the galaxy gives it in its spaces. The second also while the
    /// galaxy has no space.
    pub galaxies: BTreeMap<GalaxyId, PermSet>,
    /// The galaxy permissions it has in every galaxy, without a role there.
    pub every_galaxy: PermSet,
    /// Set for an account that somebody else acts on: it has a galaxy role
    /// that the snapshot does not have, so it may hold more than is here.
    pub unknown_role: bool,
}

impl Holdings {
    /// What the account holds, with its permissions in the spaces.
    pub fn of(
        subject: &Subject,
        spaces: BTreeMap<openseat_types::id::SpaceId, PermSet>,
    ) -> Holdings {
        Holdings::with_power(access::power(subject), subject, spaces)
    }

    /// The same as it is when the account's server roles give it `power`,
    /// which `spaces` are read by too.
    pub(crate) fn with_power(
        power: Power,
        subject: &Subject,
        spaces: BTreeMap<openseat_types::id::SpaceId, PermSet>,
    ) -> Holdings {
        let galaxies = subject
            .galaxies
            .keys()
            .map(|galaxy| {
                let held = access::galaxy_permissions_with(&power, subject, *galaxy)
                    | access::galaxy_space_power_with(&power, subject, *galaxy);
                (*galaxy, held)
            })
            .filter(|(_, held)| !held.is_empty())
            .collect();
        Holdings {
            power,
            spaces,
            galaxies,
            every_galaxy: power.every_galaxy(),
            unknown_role: false,
        }
    }

    /// Everything held in the galaxy: by a role there, and by what counts in
    /// every galaxy and every space.
    fn in_galaxy(&self, galaxy: GalaxyId) -> PermSet {
        let here = self.galaxies.get(&galaxy).copied().unwrap_or_default();
        here | self.every_galaxy | self.power.every_space
    }

    /// What `self` holds in a galaxy and `actor` does not, over all of them.
    fn beyond_in_galaxies(&self, actor: &Holdings) -> PermSet {
        self.galaxies.keys().fold(
            self.every_galaxy.difference(actor.every_galaxy),
            |beyond, galaxy| beyond | self.in_galaxy(*galaxy).difference(actor.in_galaxy(*galaxy)),
        )
    }
}

/// The permissions an actor lacks for what it tried to give.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Missing(pub PermSet);

impl std::fmt::Display for Missing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut names = self.0.names();
        names.sort_unstable();
        write!(f, "{}", names.join(", "))
    }
}

/// AC-18 for a server role: the actor holds the role's permissions, its
/// reach and its every-space set. Only an account that holds every one may
/// give the role.
pub fn may_give_server(actor: &Power, role: &ServerRoleEntry) -> Result<(), Missing> {
    let missing = role.perms.difference(actor.server)
        | role.reach.difference(actor.reach)
        | role.every_space.difference(actor.every_space);
    if missing.is_empty() {
        Ok(())
    } else {
        Err(Missing(missing))
    }
}

/// Whether a change of a space's visibility from `from` to `to` gives or
/// takes the `viewer` role from every account (or everyone): the one rule
/// `set_access` and a first deployment's project file both ask.
pub fn visibility_moves_open(from: Visibility, to: Visibility) -> bool {
    (from != Visibility::Private) != (to != Visibility::Private)
}

/// AC-18 for a space role: the actor holds the role's permissions in the
/// space.
pub fn may_give_space(actor_here: PermSet, role: PermSet) -> Result<(), Missing> {
    let missing = role.difference(actor_here);
    if missing.is_empty() {
        Ok(())
    } else {
        Err(Missing(missing))
    }
}

/// AC-18 for a galaxy role (GX-15, DL-8): the actor holds in the galaxy every
/// galaxy permission of the role, and from the galaxy itself every permission
/// of its space role. `here` is both, within the scope of the credential.
pub fn may_give_galaxy(here: PermSet, role: &GalaxyRoleEntry) -> Result<(), Missing> {
    let missing = (role.perms | role.space_perms).difference(here);
    if missing.is_empty() {
        Ok(())
    } else {
        Err(Missing(missing))
    }
}

/// Whether the target holds nothing the actor does not: its server
/// permissions, reach and every-space set each lie within the actor's, and
/// for an act on its identity, so does its set in every space of either and
/// in every galaxy. An act on the identity of an account with a role nobody
/// can read is an administrator's.
/// An administrator is within an administrator only: a credential whose
/// entries add up to every permission still does not hold `admin` (AC-18).
pub fn target_within(actor: &Holdings, target: &Holdings, act: Act) -> bool {
    let (a, t) = (&actor.power, &target.power);
    if t.admin && !a.admin {
        return false;
    }
    let server = a.server.is_superset(t.server)
        && a.reach.is_superset(t.reach)
        && a.every_space.is_superset(t.every_space);
    if !server {
        return false;
    }
    match act {
        Act::Other => true,
        Act::Identity => {
            actor
                .spaces
                .keys()
                .chain(target.spaces.keys())
                .all(|space| {
                    let mine = actor.spaces.get(space).copied().unwrap_or(PermSet::EMPTY);
                    let theirs = target.spaces.get(space).copied().unwrap_or(PermSet::EMPTY);
                    mine.is_superset(theirs)
                })
                && target.beyond_in_galaxies(actor).is_empty()
                && (a.admin || !target.unknown_role)
        }
    }
}

/// The permissions the target holds and the actor does not, for a refusal by
/// [`target_within`] to name. The space or the galaxy of one is not said: the
/// actor may not see it. Empty where the target only holds `admin` and the
/// actor every permission without it, or a role that nobody can read.
pub fn target_beyond(actor: &Holdings, target: &Holdings, act: Act) -> Missing {
    let (a, t) = (&actor.power, &target.power);
    let mut beyond = t.server.difference(a.server)
        | t.reach.difference(a.reach)
        | t.every_space.difference(a.every_space);
    if act == Act::Identity {
        for (space, theirs) in &target.spaces {
            let mine = actor.spaces.get(space).copied().unwrap_or(PermSet::EMPTY);
            beyond = beyond | theirs.difference(mine);
        }
        // What `admin` holds in every galaxy is said by naming `admin`.
        if !t.admin || a.admin {
            beyond = beyond | target.beyond_in_galaxies(actor);
        }
    }
    Missing(beyond)
}

/// What somebody who is not signed in holds in the space.
pub fn visitor_permissions(space: &SpaceAccess<'_>) -> PermSet {
    if space.visibility == Visibility::Public {
        PermSet::of(&[Perm::SpaceOpen])
    } else {
        PermSet::EMPTY
    }
}

/// The key a stored server role is looked up by. One of the two places
/// that turn a store role into a key.
fn server_key(role: ServerRole) -> Option<std::borrow::Cow<'static, str>> {
    role.key()
}

/// The key a stored space role is looked up by.
fn space_key(role: SpaceRole) -> Option<std::borrow::Cow<'static, str>> {
    role.key()
}

/// A boxed future, as the source of roles answers.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What a [`RoleWatch`] reads. The store provides it; a test can put a
/// source in front that fails on demand.
pub trait RoleSource: Send + Sync {
    fn access_revision(&self) -> BoxFuture<'_, StoreResult<i64>>;
    #[allow(clippy::type_complexity)]
    fn roles(&self) -> BoxFuture<'_, StoreResult<(Vec<RoleRow>, Vec<(GroupId, String)>)>>;
}

impl<S: Store> RoleSource for S {
    fn access_revision(&self) -> BoxFuture<'_, StoreResult<i64>> {
        Box::pin(RoleRepo::access_revision(self))
    }

    fn roles(&self) -> BoxFuture<'_, StoreResult<(Vec<RoleRow>, Vec<(GroupId, String)>)>> {
        Box::pin(async move {
            let rows = RoleRepo::list_roles(self).await?;
            let groups = RoleRepo::group_server_roles(self).await?;
            Ok((rows, groups))
        })
    }
}

/// How many times a read is repeated when the revision moves under it.
const TORN_READS: usize = 3;

/// The longest one poll may take, whatever the database does (SQLite waits
/// for its lock without a limit of its own).
const POLL_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

struct WatchState {
    snapshot: Arc<RoleSnapshot>,
    /// The time of the last good read. While the last poll failed, the
    /// first failure stands in when there was no good read.
    last_good: Option<Millis>,
    failing: bool,
    /// Whether the roles were read from the database once. Until then the
    /// seeded snapshot stands in and nothing is decided by it.
    loaded: bool,
}

/// The snapshot a node holds, with the time of its last good read.
pub struct RoleWatch {
    state: RwLock<WatchState>,
    /// Held across a read and the swap of what it read, so that a read made
    /// earlier is never swapped in after one made later.
    reading: tokio::sync::Mutex<()>,
    max_stale: Millis,
    admin_by_group: bool,
    /// The longest a load or a poll may take, the wait for the lock included.
    limit: std::time::Duration,
}

impl RoleWatch {
    /// Holds the seeded snapshot, which answers nothing ([`RoleWatch::current`]
    /// is `None`) until the first load.
    pub fn new(max_stale: Millis, admin_by_group: bool) -> RoleWatch {
        RoleWatch {
            state: RwLock::new(WatchState {
                snapshot: RoleSnapshot::seeded(),
                last_good: None,
                failing: false,
                loaded: false,
            }),
            reading: tokio::sync::Mutex::new(()),
            max_stale,
            admin_by_group,
            limit: POLL_LIMIT,
        }
    }

    #[cfg(test)]
    fn with_limit(mut self, limit: std::time::Duration) -> RoleWatch {
        self.limit = limit;
        self
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, WatchState> {
        self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, WatchState> {
        self.state.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Reads the revision, then the roles and the groups, then the revision
    /// again. When the two revisions differ it reads again, at most three
    /// times, and then gives `StoreError::Conflict`. It swaps only a
    /// snapshot whose two revisions agree, and answers the revision now
    /// held.
    pub async fn load(&self, source: &impl RoleSource, now: Millis) -> StoreResult<i64> {
        // The wait for the lock and the read share one limit: a read that
        // hangs is a failed read, and the snapshot may go stale.
        match tokio::time::timeout(self.limit, async {
            let _reading = self.reading.lock().await;
            self.load_held(source, now).await
        })
        .await
        {
            Ok(done) => done,
            Err(_) => {
                self.mark_failed(now);
                Err(StoreError::Unavailable(
                    "the roles were not read in time".to_owned(),
                ))
            }
        }
    }

    async fn load_held(&self, source: &impl RoleSource, now: Millis) -> StoreResult<i64> {
        for _ in 0..TORN_READS {
            let before = source.access_revision().await?;
            let (rows, groups) = source.roles().await?;
            let after = source.access_revision().await?;
            if before != after {
                continue;
            }
            let snapshot = Arc::new(RoleSnapshot::from_rows(
                &rows,
                &groups,
                after,
                self.admin_by_group,
            ));
            let mut state = self.write();
            state.snapshot = snapshot;
            state.last_good = Some(now);
            state.failing = false;
            state.loaded = true;
            return Ok(after);
        }
        Err(StoreError::Conflict)
    }

    /// Reads the revision. A good read sets the time; a revision other than
    /// the held one loads. True when it swapped.
    pub async fn poll(&self, source: &impl RoleSource, now: Millis) -> bool {
        let limited = async {
            let _reading = self.reading.lock().await;
            self.poll_held(source, now).await
        };
        match tokio::time::timeout(self.limit, limited).await {
            Ok(swapped) => swapped,
            // A database that does not answer in time is a failed poll.
            Err(_) => {
                self.mark_failed(now);
                false
            }
        }
    }

    async fn poll_held(&self, source: &impl RoleSource, now: Millis) -> bool {
        match source.access_revision().await {
            Err(_) => {
                self.mark_failed(now);
                false
            }
            Ok(revision) => {
                if self.read().loaded && revision == self.held().revision() {
                    let mut state = self.write();
                    state.last_good = Some(now);
                    state.failing = false;
                    return false;
                }
                match self.load_held(source, now).await {
                    Ok(_) => true,
                    // The database answers, but the revision keeps moving:
                    // the next poll reads again. It counts as a failure,
                    // for the roles are not read.
                    Err(StoreError::Conflict) => {
                        tracing::warn!(
                            "roles.poll_conflict: the access revision moved during each of \
                             {TORN_READS} reads. The next poll reads again."
                        );
                        self.mark_failed(now);
                        false
                    }
                    Err(_) => {
                        self.mark_failed(now);
                        false
                    }
                }
            }
        }
    }

    fn mark_failed(&self, now: Millis) {
        let mut state = self.write();
        state.failing = true;
        if state.last_good.is_none() {
            state.last_good = Some(now);
        }
    }

    /// The snapshot held, whatever its age.
    pub fn held(&self) -> Arc<RoleSnapshot> {
        Arc::clone(&self.read().snapshot)
    }

    /// Whether the last poll failed.
    pub fn failing(&self) -> bool {
        self.read().failing
    }

    /// The snapshot, or `None` before the first load, and when the last
    /// poll failed and the last good read is older than `max_stale`.
    pub fn current(&self, now: Millis) -> Option<Arc<RoleSnapshot>> {
        let state = self.read();
        if !state.loaded {
            return None;
        }
        let stale = state.failing
            && state
                .last_good
                .is_some_and(|at| now.saturating_sub(at) > self.max_stale);
        (!stale).then(|| Arc::clone(&state.snapshot))
    }

    /// Whether `current` would refuse at `now`.
    pub fn is_stale(&self, now: Millis) -> bool {
        self.current(now).is_none()
    }
}

/// The error of a node that has no roles it may use: before its first read,
/// or when what it read last is older than `access.max_stale`.
pub(crate) fn roles_unavailable() -> openseat_types::Error {
    openseat_types::Error::new(
        openseat_types::ErrorCode::StorageDatabaseUnavailable,
        "The Hub cannot read the roles from the database, and what it read last is too \
         old to use. Try again when the database answers.",
    )
}

/// The watch with the clock it goes by, for the parts that decide off a
/// request: following and the mail lists. They ask for the snapshot at the
/// time of each decision, and get an error that is tried again when there is
/// none that may be used.
#[derive(Clone)]
pub struct RoleView {
    watch: Arc<RoleWatch>,
    clock: Arc<dyn crate::Clock>,
}

impl RoleView {
    pub(crate) fn new(watch: Arc<RoleWatch>, clock: Arc<dyn crate::Clock>) -> RoleView {
        RoleView { watch, clock }
    }

    /// The snapshot, or `storage.database_unavailable`.
    pub fn snapshot(&self) -> openseat_types::Result<Arc<RoleSnapshot>> {
        self.watch
            .current(self.clock.now())
            .ok_or_else(roles_unavailable)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use openseat_store::model::{Owner, RolePerms};
    use std::sync::Mutex;

    pub(crate) const K2: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a62";
    pub(crate) const K3: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a63";
    pub(crate) const K4: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a64";
    pub(crate) const K5: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a65";

    pub(crate) fn row(
        kind: RoleKind,
        key: &str,
        name: &str,
        perms: PermSet,
        reach: Option<&str>,
        every_space: Option<&str>,
    ) -> RoleRow {
        RoleRow {
            kind,
            key: key.to_owned(),
            name: name.to_owned(),
            description: String::new(),
            permissions: RolePerms::Set(perms),
            reach: reach.map(str::to_owned),
            every_space: every_space.map(str::to_owned),
            space_role: None,
            locked: false,
            seeded: false,
            revision: 1,
            created_at: 0,
            updated_at: 0,
        }
    }

    pub(crate) fn seeded_rows() -> Vec<RoleRow> {
        SEEDED
            .iter()
            .map(|role| RoleRow {
                kind: role.kind,
                key: role.key.to_owned(),
                name: role.key.to_owned(),
                description: String::new(),
                permissions: if role.perms
                    == PermSet::kind(match role.kind {
                        RoleKind::Server => Kind::Server,
                        RoleKind::Space => Kind::Space,
                        RoleKind::Galaxy => Kind::Galaxy,
                    }) {
                    RolePerms::All
                } else {
                    RolePerms::Set(role.perms)
                },
                reach: role.reach.map(|r| match r {
                    Reach::All => "*".to_owned(),
                    Reach::Role(key) => key.to_owned(),
                }),
                every_space: role.every_space.map(str::to_owned),
                space_role: role.space_role.map(str::to_owned),
                locked: role.locked,
                seeded: true,
                revision: 1,
                created_at: 0,
                updated_at: 0,
            })
            .collect()
    }

    /// The seeded rows and the four custom roles of the plan.
    fn custom_rows() -> Vec<RoleRow> {
        let mut rows = seeded_rows();
        rows.push(row(
            RoleKind::Space,
            K2,
            "log-reader",
            PermSet::of(&[
                Perm::SpaceOpen,
                Perm::SpaceLogsRead,
                Perm::SpaceDeploymentsRead,
            ]),
            None,
            None,
        ));
        rows.push(row(
            RoleKind::Server,
            K3,
            "auditor",
            PermSet::EMPTY,
            Some("viewer"),
            Some("viewer"),
        ));
        rows.push(row(
            RoleKind::Server,
            K4,
            "account-manager",
            PermSet::of(&[
                Perm::ServerSpacesCreate,
                Perm::ServerUsersRead,
                Perm::ServerUsersManage,
            ]),
            Some("*"),
            None,
        ));
        rows.push(row(
            RoleKind::Server,
            K5,
            "status-reader",
            PermSet::of(&[Perm::ServerStatusRead]),
            Some("viewer"),
            None,
        ));
        rows
    }

    fn snapshot(groups: &[(GroupId, &str)], admin_by_group: bool) -> RoleSnapshot {
        let groups: Vec<(GroupId, String)> =
            groups.iter().map(|(g, k)| (*g, (*k).to_owned())).collect();
        RoleSnapshot::from_rows(&custom_rows(), &groups, 2, admin_by_group)
    }

    fn private(owner: UserId, rules: &[AccessRule]) -> SpaceAccess<'_> {
        SpaceAccess {
            owner: Owner::User(owner),
            visibility: Visibility::Private,
            rules,
        }
    }

    fn rule(principal: RulePrincipal, role: SpaceRole) -> AccessRule {
        AccessRule {
            created_at: 0,
            space_id: openseat_types::id::SpaceId::new(),
            principal,
            role,
            galaxy_bound: false,
        }
    }

    fn viewer_set() -> PermSet {
        PermSet::of(&[Perm::SpaceOpen, Perm::SpaceRunsRead])
    }

    #[test]
    fn the_decisions_of_ac_18_for_each_row_of_section_4() {
        let snap = snapshot(&[], false);
        let admin = snap.power(ServerRole::Admin, &[]);
        let manager = snap.power(ServerRole::parse(K4).unwrap(), &[]);
        let publisher = snap.power(ServerRole::Publisher, &[]);
        let entry = |key: &str| snap.server(key).unwrap().clone();
        // Giving a server role: only an account that holds all of it.
        assert!(may_give_server(&admin, &entry("admin")).is_ok());
        assert!(may_give_server(&admin, &entry(K4)).is_ok());
        assert!(may_give_server(&manager, &entry(K4)).is_ok());
        assert!(may_give_server(&manager, &entry("publisher")).is_ok());
        let missing = may_give_server(&manager, &entry("admin")).unwrap_err();
        assert!(missing.0.contains(Perm::ServerRolesManage), "{missing}");
        // A publisher lacks the manager's server permissions.
        let missing = may_give_server(&publisher, &entry(K4)).unwrap_err();
        assert!(
            missing.to_string().contains("server.users.manage"),
            "{missing}"
        );
        // The reach counts: the auditor's every-space `viewer` set is within a
        // publisher's reach but not within nothing.
        assert!(may_give_server(&publisher, &entry(K3)).is_err());
        assert!(may_give_server(&manager, &entry(K3)).is_err());
        // Giving a space role: within what the actor holds there.
        let log_reader = snap.set_of_rule_role(SpaceRole::parse(K2).unwrap());
        let owner = snap.set_of_rule_role(SpaceRole::Owner);
        assert!(may_give_space(owner, log_reader).is_ok());
        assert!(may_give_space(log_reader, owner).is_err());
        assert!(may_give_space(PermSet::EMPTY, log_reader).is_err());
        assert!(may_give_space(log_reader, PermSet::EMPTY).is_ok());
        // Acting on an account: another act counts the server side alone,
        // an act on its identity every space too.
        let space = openseat_types::id::SpaceId::new();
        let holds = |power: Power, here: PermSet| Holdings {
            power,
            spaces: [(space, here)].into_iter().collect(),
            ..Holdings::default()
        };
        let actor = holds(manager, PermSet::EMPTY);
        let plain = holds(snap.power(ServerRole::Viewer, &[]), PermSet::EMPTY);
        let owns = holds(snap.power(ServerRole::Viewer, &[]), owner);
        let above = holds(admin, owner);
        for act in [Act::Other, Act::Identity] {
            assert!(target_within(&actor, &plain, act), "{act:?}");
            assert!(!target_within(&actor, &above, act), "{act:?}");
        }
        assert!(target_within(&actor, &owns, Act::Other));
        assert!(!target_within(&actor, &owns, Act::Identity));
        // An administrator holds everything there is to hold.
        let admin_actor = holds(admin, owner);
        assert!(target_within(&admin_actor, &above, Act::Identity));
        assert!(target_within(&admin_actor, &actor, Act::Identity));
        // Everything but the word `admin` is not an administrator (AC-18).
        let mixed = holds(
            Power {
                admin: false,
                ..admin
            },
            owner,
        );
        assert!(!target_within(&mixed, &admin_actor, Act::Other));
        assert!(target_within(&mixed, &mixed, Act::Identity));
        assert!(target_within(&admin_actor, &mixed, Act::Identity));
        // A refusal names what the target holds beyond the actor: a space
        // counts for an act on the identity alone.
        assert_eq!(target_beyond(&actor, &owns, Act::Other).0, PermSet::EMPTY);
        assert_eq!(target_beyond(&actor, &owns, Act::Identity).0, owner);
        assert_eq!(
            target_beyond(&actor, &above, Act::Other).0,
            admin.server.difference(manager.server) | admin.every_space
        );
        assert_eq!(
            target_beyond(&mixed, &admin_actor, Act::Other).0,
            PermSet::EMPTY
        );
    }

    #[test]
    fn a_custom_key_given_to_an_account_and_to_a_rule_is_evaluated() {
        let snap = snapshot(&[], false);
        // The account holds the account manager's set by its key.
        let power = snap.power(ServerRole::parse(K4).unwrap(), &[]);
        assert!(power.server.contains(Perm::ServerUsersManage));
        assert!(!power.admin);
        // A rule holds the log reader's set by its key.
        let user = openseat_types::id::UserId::new();
        let rules = [rule(
            RulePrincipal::User(user),
            SpaceRole::parse(K2).unwrap(),
        )];
        let named = snap.rules_set(user, &[], false, &rules);
        assert!(named.contains(Perm::SpaceLogsRead));
        assert!(!named.contains(Perm::SpaceDeploy));
    }

    #[test]
    fn a_snapshot_read_from_the_seeded_rows_is_the_seeded_one() {
        assert_eq!(
            RoleSnapshot::from_rows(&seeded_rows(), &[], NEW_DATABASE, false),
            *RoleSnapshot::seeded()
        );
    }

    #[test]
    fn a_group_role_adds_its_permissions_but_not_its_reach_beyond_its_own() {
        let support = GroupId::new();
        let publishers = GroupId::new();
        let user = UserId::new();
        let owner = UserId::new();
        let rules = [rule(RulePrincipal::User(user), SpaceRole::Collaborator)];
        let access = private(owner, &rules);
        let snap = snapshot(&[(support, K5), (publishers, "publisher")], false);

        let plain = snap.power(ServerRole::Viewer, &[]);
        assert_eq!(
            plain.in_space(
                snap.granted(user, &[], &HeldGalaxies::new(), &access),
                &access
            ),
            viewer_set()
        );

        let power = snap.power(ServerRole::Viewer, &[support]);
        assert!(power.server.contains(Perm::ServerStatusRead));
        assert!(!power.server.contains(Perm::ServerSpacesCreate));
        assert_eq!(
            power.in_space(
                snap.granted(user, &[support], &HeldGalaxies::new(), &access),
                &access
            ),
            viewer_set()
        );

        let power = snap.power(ServerRole::Viewer, &[publishers]);
        assert!(power.server.contains(Perm::ServerSpacesCreate));
        assert_eq!(
            power.in_space(
                snap.granted(user, &[publishers], &HeldGalaxies::new(), &access),
                &access
            ),
            snap.space("collaborator").unwrap().perms
        );
    }

    #[test]
    fn an_every_space_role_reaches_every_space_and_a_reach_bounds_only_grants() {
        let auditors = GroupId::new();
        let user = UserId::new();
        let snap = snapshot(&[(auditors, K3)], false);
        let access = private(UserId::new(), &[]);
        let power = snap.power(ServerRole::Viewer, &[auditors]);
        assert_eq!(
            power.in_space(
                snap.granted(user, &[auditors], &HeldGalaxies::new(), &access),
                &access
            ),
            viewer_set()
        );
        let rules = [rule(RulePrincipal::User(user), SpaceRole::Owner)];
        let owned = private(UserId::new(), &rules);
        assert_eq!(
            power.in_space(
                snap.granted(user, &[auditors], &HeldGalaxies::new(), &owned),
                &owned
            ),
            viewer_set()
        );
        let without = snap.power(ServerRole::Viewer, &[]);
        assert_eq!(
            without.in_space(
                snap.granted(user, &[], &HeldGalaxies::new(), &access),
                &access
            ),
            PermSet::EMPTY
        );
    }

    #[test]
    fn admin_through_a_group_gives_nothing_unless_the_snapshot_allows_it() {
        let admins = GroupId::new();
        let user = UserId::new();
        let access = private(UserId::new(), &[]);
        let off = snapshot(&[(admins, "admin")], false);
        let power = off.power(ServerRole::Publisher, &[admins]);
        assert_eq!(power, off.power(ServerRole::Publisher, &[]));
        assert!(!power.admin);
        let on = snapshot(&[(admins, "admin")], true);
        let power = on.power(ServerRole::Publisher, &[admins]);
        assert_eq!(power.server, PermSet::kind(Kind::Server) | ACCOUNT);
        assert!(power.admin);
        assert_eq!(
            power.in_space(
                on.granted(user, &[admins], &HeldGalaxies::new(), &access),
                &access
            ),
            on.space("owner").unwrap().perms
        );
    }

    #[test]
    fn a_key_that_names_no_role_gives_nothing() {
        let snap = snapshot(&[], false);
        let user = UserId::new();
        let power = snap.power(ServerRole::Unknown, &[]);
        assert_eq!(power.server, ACCOUNT);
        assert!(power.reach.is_empty() && power.every_space.is_empty());

        let missing = GroupId::new();
        let mut rows = seeded_rows();
        rows.push(row(
            RoleKind::Server,
            K3,
            "auditor",
            PermSet::EMPTY,
            Some("viewer"),
            None,
        ));
        let groups = [(missing, K4.to_owned())];
        let snap = RoleSnapshot::from_rows(&rows, &groups, 2, false);
        assert_eq!(
            snap.power(ServerRole::Viewer, &[missing]),
            snap.power(ServerRole::Viewer, &[])
        );

        let rules = [rule(RulePrincipal::User(user), SpaceRole::Unknown)];
        let access = private(UserId::new(), &rules);
        let power = snap.power(ServerRole::Publisher, &[]);
        assert_eq!(
            power.in_space(
                snap.granted(user, &[], &HeldGalaxies::new(), &access),
                &access
            ),
            PermSet::EMPTY
        );

        let public = SpaceAccess {
            owner: Owner::User(UserId::new()),
            visibility: Visibility::Public,
            rules: &[],
        };
        let power = snap.power(ServerRole::Unknown, &[]);
        assert_eq!(
            power.in_space(
                snap.granted(user, &[], &HeldGalaxies::new(), &public),
                &public
            ),
            PermSet::of(&[Perm::SpaceOpen])
        );
        let all_users = SpaceAccess {
            visibility: Visibility::AllUsers,
            ..public
        };
        assert_eq!(
            power.in_space(
                snap.granted(user, &[], &HeldGalaxies::new(), &all_users),
                &all_users
            ),
            PermSet::EMPTY
        );

        let mut rows = seeded_rows();
        rows.push(row(
            RoleKind::Server,
            K5,
            "broken",
            PermSet::EMPTY,
            Some(K2),
            None,
        ));
        let snap = RoleSnapshot::from_rows(&rows, &[], 2, false);
        assert!(snap.server(K5).unwrap().reach.is_empty());
    }

    #[test]
    fn a_role_that_reaches_every_space_gives_its_read_permissions_only_unless_it_is_admin() {
        // Rows that already hold the bad state: a space role used as the
        // every-space role of a server role holds a permission that writes.
        let mut rows = seeded_rows();
        rows.push(row(
            RoleKind::Space,
            K2,
            "deployer",
            PermSet::of(&[Perm::SpaceOpen, Perm::SpaceLogsRead, Perm::SpaceDeploy]),
            None,
            None,
        ));
        rows.push(row(
            RoleKind::Server,
            K3,
            "auditor",
            PermSet::EMPTY,
            Some("viewer"),
            Some(K2),
        ));
        let snap = RoleSnapshot::from_rows(&rows, &[], 2, false);
        assert_eq!(
            snap.server(K3).unwrap().every_space,
            PermSet::of(&[Perm::SpaceOpen, Perm::SpaceLogsRead])
        );
        // `admin` keeps the whole of its every-space role.
        assert!(
            snap.server("admin")
                .unwrap()
                .every_space
                .contains(Perm::SpaceDeploy)
        );
    }

    #[test]
    fn the_limited_power_is_the_old_rule_for_the_seeded_roles_and_general_for_others() {
        let snap = snapshot(&[], false);
        let publisher = snap.power(ServerRole::Publisher, &[]);
        assert_eq!(snap.power(ServerRole::Admin, &[]).limited(), publisher);
        for role in [ServerRole::Publisher, ServerRole::Viewer] {
            let power = snap.power(role, &[]);
            assert_eq!(power.limited(), power);
            assert!(!power.beyond_limited());
        }
        assert!(snap.power(ServerRole::Admin, &[]).beyond_limited());
        let manager = GroupId::new();
        let auditors = GroupId::new();
        let snap = snapshot(&[(manager, K4), (auditors, K3)], false);
        assert!(snap.power(ServerRole::Viewer, &[manager]).beyond_limited());
        assert!(snap.power(ServerRole::Viewer, &[auditors]).beyond_limited());
        assert!(!snap.power(ServerRole::Viewer, &[]).beyond_limited());
    }

    /// A source whose answers a test sets.
    struct Fake {
        revisions: Mutex<Vec<StoreResult<i64>>>,
        last_revision: Mutex<i64>,
        rows: Mutex<Vec<RoleRow>>,
        roles_fail: Mutex<bool>,
        revision_fail: Mutex<bool>,
        moving: Mutex<bool>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                revisions: Mutex::new(Vec::new()),
                last_revision: Mutex::new(1),
                rows: Mutex::new(seeded_rows()),
                roles_fail: Mutex::new(false),
                revision_fail: Mutex::new(false),
                moving: Mutex::new(false),
            }
        }
    }

    impl RoleSource for Fake {
        fn access_revision(&self) -> BoxFuture<'_, StoreResult<i64>> {
            Box::pin(async move {
                if *self.revision_fail.lock().unwrap() {
                    return Err(StoreError::Unavailable("down".to_owned()));
                }
                if *self.moving.lock().unwrap() {
                    let mut last = self.last_revision.lock().unwrap();
                    *last += 1;
                    return Ok(*last);
                }
                let mut queue = self.revisions.lock().unwrap();
                if queue.is_empty() {
                    return Ok(*self.last_revision.lock().unwrap());
                }
                let next = queue.remove(0);
                if let Ok(value) = &next {
                    *self.last_revision.lock().unwrap() = *value;
                }
                next
            })
        }

        fn roles(&self) -> BoxFuture<'_, StoreResult<(Vec<RoleRow>, Vec<(GroupId, String)>)>> {
            Box::pin(async move {
                if *self.roles_fail.lock().unwrap() {
                    return Err(StoreError::Unavailable("down".to_owned()));
                }
                Ok((self.rows.lock().unwrap().clone(), Vec::new()))
            })
        }
    }

    #[tokio::test]
    async fn a_torn_read_is_read_again_and_a_failed_read_swaps_nothing() {
        let fake = Fake::new();
        let watch = RoleWatch::new(300_000, false);
        // Revision 2, then 3 (torn), then 3 and 3.
        *fake.revisions.lock().unwrap() = vec![Ok(2), Ok(3), Ok(3), Ok(3)];
        let mut rows = custom_rows();
        *fake.rows.lock().unwrap() = rows.clone();
        assert_eq!(watch.load(&fake, 0).await.unwrap(), 3);
        let held = watch.held();
        assert_eq!(held.revision(), 3);
        assert!(held.server(K3).is_some());

        // A source whose roles() fails: load is Err and the snapshot stays.
        *fake.roles_fail.lock().unwrap() = true;
        rows.pop();
        *fake.rows.lock().unwrap() = rows;
        *fake.revisions.lock().unwrap() = vec![Ok(4), Ok(4)];
        assert!(watch.load(&fake, 1).await.is_err());
        assert!(Arc::ptr_eq(&held, &watch.current(1).unwrap()));

        // A revision that moves at every read: Conflict after three reads.
        *fake.roles_fail.lock().unwrap() = false;
        *fake.moving.lock().unwrap() = true;
        assert!(matches!(
            watch.load(&fake, 2).await,
            Err(StoreError::Conflict)
        ));
        assert!(Arc::ptr_eq(&held, &watch.current(2).unwrap()));
    }

    #[tokio::test]
    async fn a_watch_answers_nothing_before_its_first_load() {
        let fake = Fake::new();
        let watch = RoleWatch::new(300_000, false);
        assert!(watch.current(0).is_none());
        assert!(watch.is_stale(0));
        watch.load(&fake, 0).await.unwrap();
        assert!(watch.current(0).is_some());
    }

    tokio::task_local! {
        /// Which of two readers asks: 1 is the slow one that began first.
        static READER: u8;
    }

    /// Two reads of the roles: the first slow and consistent at revision 1,
    /// the second fast and consistent at 2. The one that began later is the
    /// one that must stay, as when a change and a poll meet.
    struct Ordered {
        first: Vec<RoleRow>,
        second: Vec<RoleRow>,
    }

    impl RoleSource for Ordered {
        fn access_revision(&self) -> BoxFuture<'_, StoreResult<i64>> {
            Box::pin(async move { Ok(if READER.get() == 1 { 1 } else { 2 }) })
        }

        fn roles(&self) -> BoxFuture<'_, StoreResult<(Vec<RoleRow>, Vec<(GroupId, String)>)>> {
            Box::pin(async move {
                if READER.get() == 1 {
                    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                    Ok((self.first.clone(), Vec::new()))
                } else {
                    Ok((self.second.clone(), Vec::new()))
                }
            })
        }
    }

    #[tokio::test]
    async fn an_older_read_is_never_swapped_in_after_a_newer_one() {
        let source = Ordered {
            first: seeded_rows(),
            second: custom_rows(),
        };
        let watch = RoleWatch::new(300_000, false);
        let (a, b) = tokio::join!(
            READER.scope(1, watch.load(&source, 0)),
            READER.scope(2, async {
                tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                watch.load(&source, 1).await
            })
        );
        a.unwrap();
        b.unwrap();
        assert_eq!(watch.held().revision(), 2);
        assert!(watch.held().server(K3).is_some());
    }

    /// A source that never answers.
    struct Hung;

    impl RoleSource for Hung {
        fn access_revision(&self) -> BoxFuture<'_, StoreResult<i64>> {
            Box::pin(std::future::pending())
        }

        fn roles(&self) -> BoxFuture<'_, StoreResult<(Vec<RoleRow>, Vec<(GroupId, String)>)>> {
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test]
    async fn a_read_that_hangs_is_a_failed_one_and_the_snapshot_goes_stale() {
        const MINUTE: Millis = 60_000;
        let fake = Fake::new();
        let watch =
            RoleWatch::new(5 * MINUTE, false).with_limit(std::time::Duration::from_millis(50));
        watch.load(&fake, 0).await.unwrap();
        assert!(watch.current(0).is_some());
        // A poll that hangs ends at its limit and counts as a failure.
        assert!(!watch.poll(&Hung, MINUTE).await);
        assert!(watch.failing());
        // A load that hangs is an error and a failure too.
        assert!(watch.load(&Hung, 2 * MINUTE).await.is_err());
        assert!(watch.current(3 * MINUTE).is_some());
        assert!(watch.current(7 * MINUTE).is_none());
    }

    #[tokio::test]
    async fn the_snapshot_is_served_until_max_stale_and_then_refused() {
        const MINUTE: Millis = 60_000;
        let fake = Fake::new();
        let watch = RoleWatch::new(5 * MINUTE, false);
        // A watch that was not loaded answers nothing; the first poll loads.
        assert!(watch.current(0).is_none());
        assert!(watch.poll(&fake, 0).await);
        assert!(watch.current(0).is_some());
        *fake.revision_fail.lock().unwrap() = true;
        assert!(!watch.poll(&fake, MINUTE).await);
        assert!(watch.failing());
        assert!(watch.current(MINUTE).is_some());
        assert!(!watch.poll(&fake, 6 * MINUTE).await);
        assert!(watch.current(6 * MINUTE).is_none());
        // The source answers again with the same revision.
        *fake.revision_fail.lock().unwrap() = false;
        assert!(!watch.poll(&fake, 7 * MINUTE).await);
        assert!(!watch.failing());
        assert!(watch.current(7 * MINUTE).is_some());
        // A change is loaded by the next poll.
        *fake.revisions.lock().unwrap() = vec![Ok(2), Ok(2), Ok(2)];
        *fake.rows.lock().unwrap() = custom_rows();
        assert!(watch.poll(&fake, 8 * MINUTE).await);
        assert_eq!(watch.held().revision(), 2);
    }

    #[test]
    fn a_snapshot_finds_roles_by_name() {
        let snap = snapshot(&[], false);
        assert_eq!(snap.server_by_name("auditor").unwrap().key, K3);
        assert_eq!(snap.space_by_name("log-reader").unwrap().key, K2);
        let names: Vec<&str> = snap.server_roles().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "account-manager",
                "admin",
                "auditor",
                "publisher",
                "status-reader",
                "viewer"
            ]
        );
    }
}
