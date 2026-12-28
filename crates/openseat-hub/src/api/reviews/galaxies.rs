//! The changes of galaxies in a review (GX5; galaxies design, part A §7): a
//! member, the bounds, and a space that gets another owner.
//!
//! A change is prepared by the check of its route's row, made for the person,
//! and by the checks of the act that write nothing, so the review is refused
//! where the route would refuse. It notes what it showed by id and revision.
//! At the agreement the handler of the route makes it, checks the permission
//! again, and compares what each name stands for with what was noted. What is
//! not compared again inside the write itself (who is in a group, the rules
//! that count for a member, what comes with a space) may still change in the
//! milliseconds between the comparison and the write; that is accepted.

use super::rule_principal;
use super::{
    ApiResult, App, Caller, Ctx, Done, Error, ErrorCode, NotedRole, Principal, PrincipalKind,
    ReviewChange, RoleKind, Route, Row, Shape, Stored, Who, Whose, bad, count, error_of,
    gains_and_losses, group_named, member_ids, permission_text, role_as_noted, role_text,
    roles_named_by, rules, types, visible,
};
use crate::api::access::space_name;
use crate::api::galaxies::{NotedMember, delete_member_noting, principal_of, put_member_noting};
use crate::api::galaxy_spaces::{
    NotedMove, accept_noting, adopt_noting, offer_to_its_account, put_bounds_noting,
    put_offer_noting, receiver,
};
use crate::api::route_table::check::{GrantedGalaxy, effective_subject, of_person};
use openseat_store::model::{Galaxy, OfferEnd, Owner, Principal as Member, RoleRow, Space};
use openseat_store::repo::{
    AccessRepo, GalaxyRepo, GroupRepo, IntegrationRepo, NotifyRepo, RoleRepo, SpaceRepo,
    StoreError, UserRepo, VolumeRepo,
};
use openseat_types::api::galaxies::PutBounds;
use openseat_types::api::hub_socket::AttachedAs;
use openseat_types::api::reviews::SpaceMoveTo;
use openseat_types::id::{GalaxyId, SpaceId};
use openseat_types::permissions::Perm;
use openseat_types::units::ByteSize;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// The most names a line of the page lists.
const MAX_NAMED: usize = 100;

/// Where a space goes, as the review noted it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Destination {
    /// Into the galaxy, whose members were those of this control revision.
    Galaxy {
        control: i64,
        /// The groups among the members, with the accounts in them, which
        /// change without the galaxy.
        #[serde(default)]
        groups: Vec<NotedGroup>,
        /// The galaxy roles of the members, and the space roles those give.
        #[serde(default)]
        roles: Vec<NotedRole>,
        #[serde(default)]
        names: Vec<NotedRole>,
    },
    /// Offered to the account.
    Account(Who),
    /// To the person, by the offer that this account made at this time.
    Me {
        by: String,
        offered_at: i64,
        comes: Comes,
    },
}

/// A group that a change reaches, with the ids of who is in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotedGroup {
    pub group: Who,
    pub member_ids: Vec<String>,
}

/// A rule that counts only for a member, by its space and its role.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BoundRule {
    pub space: String,
    pub role: String,
}

/// How much comes with a space, as an offer says it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comes {
    pub secrets: u64,
    pub attachments: u64,
    pub rules: u64,
    pub source: bool,
}

impl Comes {
    async fn of(app: &App, space: SpaceId) -> Result<Self, Error> {
        let store = &app.store;
        let rules = store.list_access_rules(space).await?;
        Ok(Self {
            secrets: store.list_secrets(space).await?.len() as u64,
            attachments: store.attachments(space).await?.len() as u64,
            rules: rules.iter().filter(|rule| !rule.galaxy_bound).count() as u64,
            source: store.source(space).await?.is_some(),
        })
    }

    fn text(&self) -> String {
        format!(
            "{}, {}, {} and {}",
            count(self.secrets, "secret"),
            count(self.attachments, "attached integration"),
            count(self.rules, "access rule"),
            if self.source {
                "its Git source"
            } else {
                "no Git source"
            }
        )
    }
}

/// The route that makes the move somebody asks for.
pub(super) fn asked_route(to: &SpaceMoveTo) -> &'static Route {
    match to {
        SpaceMoveTo::Galaxy(_) => &types::galaxies::ADOPT,
        SpaceMoveTo::Account(_) => &types::galaxies::PUT_OFFER,
        SpaceMoveTo::Me => &types::galaxies::ACCEPT,
    }
}

pub(super) fn move_route(to: &Destination) -> &'static Route {
    match to {
        Destination::Galaxy { .. } => &types::galaxies::ADOPT,
        Destination::Account(_) => &types::galaxies::PUT_OFFER,
        Destination::Me { .. } => &types::galaxies::ACCEPT,
    }
}

pub(super) fn member_route(gets_a_role: bool) -> &'static Route {
    if gets_a_role {
        &types::galaxies::PUT_MEMBER
    } else {
        &types::galaxies::DELETE_MEMBER
    }
}

/// The person behind the dashboard's token as the caller of `route`: what the
/// person may do, not what the token may.
///
/// What an account holds by its server role alone counts only after a fresh
/// sign-in (DB-25 (3)), and the acts of a galaxy are refused without one. To
/// accept an offer is the act of the account it is made to.
fn person_for(app: &App, caller: &Caller, route: &'static Route) -> ApiResult<Caller> {
    let accepts = route.path == types::galaxies::ACCEPT.path;
    if !accepts && effective_subject(app, &caller.p).limited {
        return Err(Error::new(
            ErrorCode::AuthFreshSigninRequired,
            "This change of a galaxy needs a sign-in within the last 15 minutes. Sign in again, \
             and the dashboard returns here.",
        )
        .into());
    }
    of_person(caller.p.as_the_person(), caller.ctx.clone(), route)
}

fn galaxy_who(galaxy: &Galaxy) -> Who {
    Who {
        name: galaxy.name.to_string(),
        id: galaxy.id.to_string(),
    }
}

fn listed(names: &[String]) -> String {
    let mut text = names[..names.len().min(MAX_NAMED)].join(", ");
    if names.len() > MAX_NAMED {
        text.push_str(&format!(" and {} more", names.len() - MAX_NAMED));
    }
    text
}

/// Spaces of a galaxy: those the person may open by name, the others as a
/// number.
#[derive(Default)]
struct Spaces {
    named: Vec<String>,
    others: u64,
}

impl Spaces {
    fn add(&mut self, name: &str, opens: bool) {
        if opens {
            self.named.push(visible(name));
        } else {
            self.others += 1;
        }
    }

    fn is_empty(&self) -> bool {
        self.named.is_empty() && self.others == 0
    }

    /// "no space", "2 spaces: a, b", "1 space you cannot open", "3 spaces: a,
    /// b, and 1 you cannot open".
    fn text(&self) -> String {
        let all = count(self.named.len() as u64 + self.others, "space");
        match (self.named.is_empty(), self.others) {
            (true, 0) => "no space".to_owned(),
            (true, _) => format!("{all} you cannot open"),
            (false, 0) => format!("{all}: {}", listed(&self.named)),
            (false, others) => format!(
                "{all}: {}, and {others} you cannot open",
                listed(&self.named)
            ),
        }
    }
}

/// What the galaxy's spaces have of a member.
#[derive(Default)]
struct Reached {
    all: Spaces,
    /// Those with a rule that counts only for a member and names the member,
    /// or someone of the group, by the name of the space role it gives.
    bound: BTreeMap<String, Spaces>,
    /// The same rules, for the review to note.
    rules: BTreeSet<BoundRule>,
    /// Those that the account offered to another.
    offered: Spaces,
}

impl Reached {
    /// "the space role viewer in 2 spaces: a, b; the space role ...".
    fn bound_text(&self) -> String {
        let text = |(role, spaces): (&String, &Spaces)| {
            format!("the space role {} in {}", visible(role), spaces.text())
        };
        self.bound.iter().map(text).collect::<Vec<_>>().join("; ")
    }

    fn noted(&self) -> Vec<BoundRule> {
        self.rules.iter().cloned().collect()
    }
}

async fn reached(
    app: &App,
    person: &Principal,
    galaxy: GalaxyId,
    member: Member,
) -> Result<Reached, Error> {
    let store = &app.store;
    let mut who = vec![member];
    if let Member::Group(id) = member {
        let members = store.list_group_members(id).await?;
        who.extend(members.into_iter().map(|user| Member::User(user.id)));
    }
    let subject = effective_subject(app, person);
    let mut reached = Reached::default();
    for space in store.list_spaces().await? {
        if space.owner.galaxy() != Some(galaxy) {
            continue;
        }
        let held = store.list_access_rules(space.id).await?;
        let opens = rules::space_permissions(&subject, &rules::SpaceAccess::of(&space, &held))
            .contains(Perm::SpaceOpen);
        let name = space.name.as_str();
        reached.all.add(name, opens);
        for rule in held
            .iter()
            .filter(|rule| rule.galaxy_bound && who.contains(&rule.principal))
        {
            let noted = BoundRule {
                space: space.id.to_string(),
                role: rule.role.key().unwrap_or_default().into_owned(),
            };
            // One line for the rules of several members of a group.
            if reached.rules.insert(noted) {
                let role = space_name(app, rule.role).map_err(error_of)?;
                reached.bound.entry(role).or_default().add(name, opens);
            }
        }
        let offer = store.offer(space.id).await?;
        if offer.is_some_and(|offer| member == Member::User(offer.by_user)) {
            reached.offered.add(name, opens);
        }
    }
    Ok(reached)
}

/// The names of the permissions of the space role that the galaxy role
/// gives, as the store has it.
async fn gives_in_spaces(app: &App, role: Option<&RoleRow>) -> Result<Vec<String>, Error> {
    let Some(key) = role.and_then(|role| role.space_role.as_deref()) else {
        return Ok(Vec::new());
    };
    let row = app.store.role(RoleKind::Space, key).await?;
    let names = row.map(|row| row.permissions.set(RoleKind::Space).names());
    Ok(names
        .unwrap_or_default()
        .into_iter()
        .map(str::to_owned)
        .collect())
}

/// A change of a member or of the bounds, with the galaxy's name and its
/// revision.
pub(super) async fn prepare(
    app: &Arc<App>,
    caller: &Caller,
    change: &ReviewChange,
) -> ApiResult<(Stored, String, i64)> {
    match change {
        ReviewChange::GalaxyMember {
            galaxy,
            principal_kind,
            principal,
            role,
        } => {
            let member = (*principal_kind, principal.as_str());
            prepare_member(app, caller, galaxy, member, role.as_deref()).await
        }
        ReviewChange::GalaxyBounds { galaxy, bounds } => {
            prepare_bounds(app, caller, galaxy, *bounds).await
        }
        _ => Err(bad("this is no change of a galaxy").into()),
    }
}

fn kind_word(kind: PrincipalKind) -> &'static str {
    match kind {
        PrincipalKind::User => "user",
        PrincipalKind::Group => "group",
    }
}

async fn prepare_member(
    app: &Arc<App>,
    caller: &Caller,
    galaxy: &str,
    (kind, name): (PrincipalKind, &str),
    role: Option<&str>,
) -> ApiResult<(Stored, String, i64)> {
    let person = person_for(app, caller, member_route(role.is_some()))?;
    let GrantedGalaxy { galaxy, .. } = person.galaxy(app, galaxy).await?;
    let (member, _) = principal_of(app, kind_word(kind), name).await?;
    let planned = app
        .auth
        .check_galaxy_member(&person.p, galaxy.id, member, role)
        .await?;
    let was = match &planned.before {
        Some(before) => app.store.role(RoleKind::Galaxy, &before.role).await?,
        None => None,
    };
    let new = planned.role;
    let held = planned.before.as_ref().map(|member| member.role.as_str());
    if let Some(new) = &new
        && held == Some(new.key.as_str())
    {
        return Err(bad(format!(
            "The {} {} has the galaxy role {} in the galaxy {} already.",
            kind_word(kind),
            visible(name),
            visible(&new.name),
            galaxy.name
        ))
        .into());
    }
    let (id, member_ids) = match member {
        Member::User(id) => (id.to_string(), None),
        Member::Group(id) => {
            let group = group_named(app, name).await?;
            (id.to_string(), Some(member_ids(app, &group).await?))
        }
    };
    let who = Who {
        name: name.to_owned(),
        id,
    };
    let whom = match &member_ids {
        Some(members) => format!(
            "group {}, with {},",
            who.text(),
            count(members.len() as u64, "member")
        ),
        None => format!("user {}", who.text()),
    };
    let mut names = Vec::new();
    for role in [&was, &new].into_iter().flatten() {
        names.extend(roles_named_by(app, role).await?);
    }
    let shape = |role: &Option<RoleRow>| role.as_ref().map(|r| Shape::of(app, r)).transpose();
    let reached = reached(app, &person.p, galaxy.id, member).await?;
    let bound = reached.noted();
    let shown = MemberWords {
        galaxy: galaxy.name.as_str(),
        whom: &whom,
        is_group: member_ids.is_some(),
        was: shape(&was)?,
        becomes: shape(&new)?,
        spaces_was: gives_in_spaces(app, was.as_ref()).await?,
        spaces_become: gives_in_spaces(app, new.as_ref()).await?,
        reached,
    }
    .lines();
    Ok((
        Stored::GalaxyMember {
            galaxy: galaxy_who(&galaxy),
            principal_kind: kind,
            principal: who,
            revision: planned.before.map_or(0, |member| member.revision),
            was: was.as_ref().map(NotedRole::of),
            role: new.as_ref().map(NotedRole::of),
            names,
            member_ids,
            bound,
            shown,
        },
        galaxy.name.to_string(),
        galaxy.revision,
    ))
}

/// What the page says of a change of a member.
struct MemberWords<'a> {
    galaxy: &'a str,
    /// "user x (id ...)", after "The" or "the".
    whom: &'a str,
    is_group: bool,
    was: Option<Shape>,
    becomes: Option<Shape>,
    spaces_was: Vec<String>,
    spaces_become: Vec<String>,
    reached: Reached,
}

impl MemberWords<'_> {
    fn lines(&self) -> Vec<String> {
        let (galaxy, whom) = (visible(self.galaxy), self.whom);
        let mut lines = Vec::new();
        match (&self.was, &self.becomes) {
            (_, None) => return self.leaves(),
            (None, Some(new)) => {
                lines.push(format!(
                    "The {whom} becomes a member of the galaxy {galaxy} with the galaxy role {}.",
                    visible(&new.name)
                ));
                for name in &new.permissions {
                    lines.push(format!("It gives {}", permission_text(name)));
                }
                lines.push(match &new.space_role {
                    Some(role) => format!(
                        "In every space of the galaxy, private ones and those made later too, it \
                         gives the space role {}: {}.",
                        visible(role),
                        self.spaces_become.join(", ")
                    ),
                    None => "It opens no space of the galaxy by itself.".to_owned(),
                });
            }
            (Some(was), Some(new)) => {
                lines.push(format!(
                    "The galaxy role of the {whom} in the galaxy {galaxy} changes from {} to {}.",
                    visible(&was.name),
                    visible(&new.name)
                ));
                lines.extend(gains_and_losses(Whose::Holders, was, new));
                let beyond = |one: &[String], other: &[String]| -> String {
                    let more = one.iter().filter(|name| !other.contains(name));
                    more.cloned().collect::<Vec<_>>().join(", ")
                };
                for (what, names) in [
                    ("gain", beyond(&self.spaces_become, &self.spaces_was)),
                    ("lose", beyond(&self.spaces_was, &self.spaces_become)),
                ] {
                    if !names.is_empty() {
                        lines.push(format!(
                            "In every space of the galaxy, those made later too, they {what} \
                             {names}."
                        ));
                    }
                }
            }
        }
        lines.push(format!("The galaxy has {}.", self.reached.all.text()));
        if self.is_group {
            lines.push(
                "Every member of the group gets it at once, and so does everyone who comes into \
                 the group later."
                    .to_owned(),
            );
        }
        lines.push(
            "The server role of an account stays the limit of what it may do in a space."
                .to_owned(),
        );
        if self.was.is_none() && !self.reached.bound.is_empty() {
            lines.push(format!(
                "A rule that counts only for a member of the galaxy starts counting again: {}.",
                self.reached.bound_text()
            ));
        }
        lines
    }

    fn leaves(&self) -> Vec<String> {
        let mut lines = vec![format!(
            "The {} is no longer a member of the galaxy {}, which has {}.",
            self.whom,
            visible(self.galaxy),
            self.reached.all.text()
        )];
        if let Some(was) = &self.was {
            let there = match &was.space_role {
                Some(role) => format!(
                    ", and the space role {} in every space of it",
                    visible(role)
                ),
                None => String::new(),
            };
            lines.push(format!(
                "What the galaxy role {} gives ends at once: {}{there}.",
                visible(&was.name),
                was.permissions.join(", ")
            ));
        }
        if !self.reached.bound.is_empty() {
            lines.push(format!(
                "A rule that counts only for a member of the galaxy stops counting, for who is \
                 no member in another way: {}.",
                self.reached.bound_text()
            ));
        }
        if !self.reached.offered.is_empty() {
            lines.push(format!(
                "The offers to another account that they made end, of {}.",
                self.reached.offered.text()
            ));
        }
        lines.push(
            "What another membership, a rule of a space or its visibility gives them stays."
                .to_owned(),
        );
        lines
    }
}

async fn prepare_bounds(
    app: &Arc<App>,
    caller: &Caller,
    galaxy: &str,
    bounds: PutBounds,
) -> ApiResult<(Stored, String, i64)> {
    let person = person_for(app, caller, &types::galaxies::PUT_BOUNDS)?;
    let GrantedGalaxy { galaxy, .. } = person.any_galaxy(app, galaxy).await?;
    let (was, becomes) = app
        .auth
        .check_galaxy_bounds(&person.p, galaxy.id, None, bounds)
        .await?;
    if was.bounds == becomes.bounds {
        let none = format!("This changes no bound of the galaxy {}.", galaxy.name);
        return Err(bad(none).into());
    }
    let has = app.store.galaxy_counts(galaxy.id).await?;
    let (old, new) = (&was.bounds, &becomes.bounds);
    let mut shown = vec![format!("The bounds of the galaxy {} change.", galaxy.name)];
    if old.max_spaces != new.max_spaces {
        shown.push(format!(
            "The most spaces it may have (max_spaces) changes from {} to {}. It has {} now.",
            old.max_spaces,
            new.max_spaces,
            count(has.spaces, "space")
        ));
    }
    if old.max_volumes != new.max_volumes {
        shown.push(format!(
            "The most volumes it may have (max_volumes) changes from {} to {}. It has {} now.",
            old.max_volumes,
            new.max_volumes,
            count(has.volumes, "volume")
        ));
    }
    if old.volume_quota != new.volume_quota {
        let size = ByteSize::from_bytes;
        shown.push(format!(
            "The most that the quotas of its volumes may add up to (volume_quota) changes from \
             {} to {}. They add up to {} now.",
            size(old.volume_quota),
            size(new.volume_quota),
            size(has.quota_used)
        ));
    }
    shown.push(
        "A bound below what the galaxy has takes nothing away: it refuses only what would be new."
            .to_owned(),
    );
    Ok((
        Stored::GalaxyBounds {
            galaxy: galaxy_who(&was),
            revision: was.revision,
            bounds,
            shown,
        },
        was.name.to_string(),
        was.revision,
    ))
}

/// A space that gets another owner, with the space as it was read.
pub(super) async fn prepare_move(
    app: &Arc<App>,
    caller: &Caller,
    space: &str,
    to: &SpaceMoveTo,
) -> ApiResult<(Stored, Space)> {
    match to {
        SpaceMoveTo::Galaxy(galaxy) => prepare_adoption(app, caller, galaxy, space).await,
        SpaceMoveTo::Account(account) => prepare_offer(app, caller, space, account).await,
        SpaceMoveTo::Me => prepare_acceptance(app, caller, space).await,
    }
}

/// Refuses, as the move would, where the new owner has a space with the same
/// name of a Connect item.
async fn refuse_taken_name(app: &App, space: &Space, to: Owner) -> Result<(), Error> {
    let name = |space: &Space| {
        let external = space.external.as_ref();
        external.map(|e| e.name.clone()).filter(|n| !n.is_empty())
    };
    let Some(wanted) = name(space) else {
        return Ok(());
    };
    let theirs = app.store.list_spaces().await?;
    if theirs
        .iter()
        .any(|other| other.owner == to && name(other).as_ref() == Some(&wanted))
    {
        return Err(StoreError::ExternalNameTaken.into());
    }
    Ok(())
}

/// What ends for every space that gets another owner.
const ENDS_WITH_A_MOVE: &str = "These end with it: what its viewers agreed that integrations may \
     do for them, the owner's approval of its state, and its access to its own state over its Hub \
     socket. Who has it open is asked again whether they may, and its instances are replaced.";

async fn notification_text(app: &App, space: SpaceId) -> Result<Option<String>, Error> {
    let there = app.store.notify(space).await?.is_some();
    Ok(there.then(|| {
        "Its notification is suspended, and the calls that wait for it are deleted.".to_owned()
    }))
}

async fn prepare_adoption(
    app: &Arc<App>,
    caller: &Caller,
    galaxy: &str,
    space: &str,
) -> ApiResult<(Stored, Space)> {
    let person = person_for(app, caller, &types::galaxies::ADOPT)?;
    let (GrantedGalaxy { galaxy, .. }, granted) = person.space_to_adopt(app, galaxy, space).await?;
    let space = granted.space;
    app.auth.may_adopt(&person.p, &galaxy, &space).await?;
    // What the store's move refuses, before the page is made. A deployment
    // that runs is over by then, or refuses the move.
    let store = &app.store;
    let mut as_owner = Vec::new();
    for attached in store.attachments(space.id).await? {
        if attached.attached_as == AttachedAs::Owner {
            let integration = store.integration(attached.integration_id).await?;
            as_owner.extend(integration.map(|i| i.name));
        }
    }
    if !as_owner.is_empty() {
        as_owner.sort();
        return Err(StoreError::OwnerAttachments(as_owner).into());
    }
    let max = u64::from(galaxy.bounds.max_spaces);
    if store.galaxy_counts(galaxy.id).await?.spaces >= max {
        let bound = "max_spaces";
        return Err(StoreError::AtLimit { bound, max }.into());
    }
    refuse_taken_name(app, &space, Owner::Galaxy(galaxy.id)).await?;
    let mut shown = vec![format!(
        "The space {} moves into the galaxy {}, which owns it from then on.",
        space.name, galaxy.name
    )];
    let keeps = store.role(RoleKind::Space, "collaborator").await?;
    let keeps = keeps.map_or_else(|| "collaborator".to_owned(), |role| visible(&role.name));
    if let Some(owner) = space.owner.user() {
        let account = store.user(owner).await?;
        let account = account.map_or_else(|| "unknown".to_owned(), |user| visible(&user.name));
        let held = store.galaxy_roles_of_user(owner).await?;
        let now = if held.iter().any(|(id, _)| *id == galaxy.id) {
            ""
        } else {
            " It is no member of the galaxy now, so this rule gives it nothing."
        };
        shown.push(format!(
            "The account {account} no longer owns it. It keeps the space role {keeps} there by a \
             rule that counts while it is a member of the galaxy.{now}"
        ));
    }
    let members = members_of(app, &galaxy).await?;
    shown.extend(members.lines);
    shown.push(ENDS_WITH_A_MOVE.to_owned());
    shown.extend(notification_text(app, space.id).await?);
    shown.push(
        "Its rules, versions, secrets and addresses stay, and the galaxy decides on them. Only \
         an offer to an account takes it out of the galaxy again."
            .to_owned(),
    );
    let stored = Stored::SpaceMove {
        to: Destination::Galaxy {
            control: galaxy.control_revision,
            groups: members.groups,
            roles: members.roles,
            names: members.names,
        },
        galaxy: galaxy_who(&galaxy),
        shown,
    };
    Ok((stored, space))
}

/// The members of a galaxy, as the page of a move into it says and notes
/// them.
struct Members {
    lines: Vec<String>,
    groups: Vec<NotedGroup>,
    roles: Vec<NotedRole>,
    names: Vec<NotedRole>,
}

/// What the members of the galaxy hold in a space that comes into it, a line
/// for each galaxy role: the accounts as a number, the groups by name.
async fn members_of(app: &App, galaxy: &Galaxy) -> Result<Members, Error> {
    let store = &app.store;
    let mut held: BTreeMap<String, (u64, Vec<NotedGroup>)> = BTreeMap::new();
    for member in store.galaxy_members(galaxy.id).await? {
        let (accounts, groups) = held.entry(member.role).or_default();
        match member.principal {
            Member::User(_) => *accounts += 1,
            Member::Group(id) => {
                if let Some(group) = store.group(id).await? {
                    groups.push(NotedGroup {
                        member_ids: member_ids(app, &group).await?,
                        group: Who {
                            name: group.name,
                            id: id.to_string(),
                        },
                    });
                }
            }
        }
    }
    let mut members = Members {
        lines: Vec::new(),
        groups: Vec::new(),
        roles: Vec::new(),
        names: Vec::new(),
    };
    for (key, (accounts, mut groups)) in held {
        let Some(role) = store.role(RoleKind::Galaxy, &key).await? else {
            continue;
        };
        groups.sort_by(|a, b| a.group.name.cmp(&b.group.name));
        let gives = Shape::of(app, &role)?.space_role;
        let gives = match gives {
            Some(gives) => format!(
                "the space role {}: {}",
                visible(&gives),
                gives_in_spaces(app, Some(&role)).await?.join(", ")
            ),
            None => "nothing".to_owned(),
        };
        let mut by = Vec::new();
        if accounts > 0 {
            by.push(count(accounts, "account"));
        }
        for noted in &groups {
            by.push(format!(
                "the group {} with {} now and whoever is in it later too",
                noted.group.text(),
                count(noted.member_ids.len() as u64, "account")
            ));
        }
        members.lines.push(format!(
            "From then on the members of the galaxy hold in it, by the galaxy role {} {gives}. \
             It is held by {}.",
            visible(&role.name),
            by.join(", and ")
        ));
        members.roles.push(NotedRole::of(&role));
        members.names.extend(roles_named_by(app, &role).await?);
        members.groups.extend(groups);
    }
    Ok(members)
}

async fn prepare_offer(
    app: &Arc<App>,
    caller: &Caller,
    name: &str,
    account: &str,
) -> ApiResult<(Stored, Space)> {
    let person = person_for(app, caller, &types::galaxies::PUT_OFFER)?;
    let store = &app.store;
    // The route names the galaxy; here the space says it, to who opens it.
    let missing = || crate::api::not_found("space with this name");
    let space = store.space_by_name(name).await?.ok_or_else(missing)?;
    let held = store.list_access_rules(space.id).await?;
    let subject = effective_subject(app, &person.p);
    if !rules::space_permissions(&subject, &rules::SpaceAccess::of(&space, &held))
        .contains(Perm::SpaceOpen)
    {
        return Err(missing());
    }
    let galaxy = match space.owner.galaxy() {
        Some(id) => store.galaxy_name(id).await?.unwrap_or_default(),
        // Refused with the reason: no galaxy owns the space.
        None => {
            app.auth.may_offer(&person.p, &space).await?;
            return Err(missing());
        }
    };
    let (GrantedGalaxy { galaxy, .. }, granted) = person.galaxy_space(app, &galaxy, name).await?;
    let space = granted.space;
    app.auth.may_offer(&person.p, &space).await?;
    let to = receiver(app, account).await?;
    let ends = app.auth.check_offer(&person.p, &space).await?;
    let to = Who {
        name: to.name,
        id: to.id.to_string(),
    };
    let access = crate::api::access::access_out(app, &space, granted.rules).await?;
    let mounts = store.mounts_of_space(space.id).await?;
    let comes = Comes::of(app, space.id).await?;
    let mut shown = vec![
        format!(
            "The space {} of the galaxy {} is offered to the user {}, for seven days.",
            space.name,
            galaxy.name,
            to.text()
        ),
        "Nothing moves until they accept, and the offer can be withdrawn until then.".to_owned(),
        "Once they accept, the space is theirs: they hold everything in it, and the galaxy \
         nothing. What the members of the galaxy hold in it by their galaxy roles ends."
            .to_owned(),
    ];
    if let Some((old, why)) = ends {
        shown.push(format!(
            "The offer of it to the account {}, {}, ends.",
            visible(&crate::api::user_name(app, old.to_user).await),
            match why {
                OfferEnd::Expired => "which is past its time",
                _ => "whose maker may no longer make it",
            }
        ));
    }
    if !access.galaxy_bound.is_empty() {
        let bound = access.galaxy_bound.iter();
        let bound: Vec<String> = bound.map(|rule| role_text(rule, &[])).collect();
        shown.push(format!(
            "The rules that count only for members of the galaxy end: {}.",
            listed(&bound)
        ));
    }
    if !mounts.is_empty() {
        let mounts: Vec<String> = mounts
            .iter()
            .map(|(mount, volume)| {
                let (volume, path) = (visible(&volume.name), visible(&mount.path));
                format!("the volume {volume} at {path}")
            })
            .collect();
        shown.push(format!(
            "The space no longer mounts {}. The volumes and their files stay in the galaxy.",
            listed(&mounts)
        ));
    }
    shown.push(ENDS_WITH_A_MOVE.to_owned());
    shown.extend(notification_text(app, space.id).await?);
    shown.push(format!(
        "These go with it, and are theirs to use: {}, and its versions and addresses.",
        comes.text()
    ));
    let stored = Stored::SpaceMove {
        to: Destination::Account(to),
        galaxy: galaxy_who(&galaxy),
        shown,
    };
    Ok((stored, space))
}

/// The page says what `GET /offers` says of the space, and no name that is
/// in it: the person may not open it yet.
async fn prepare_acceptance(
    app: &Arc<App>,
    caller: &Caller,
    name: &str,
) -> ApiResult<(Stored, Space)> {
    let person = person_for(app, caller, &types::galaxies::ACCEPT)?;
    let (offer, space) = person.offered(app, name).await?;
    app.auth.may_accept(&person.p, &offer, &space).await?;
    let said = offer_to_its_account(app, &offer, &space).await?;
    // An offer stands only for a space of a galaxy.
    let galaxy = space.owner.galaxy();
    let galaxy = galaxy.ok_or_else(openseat_auth::galaxies::no_offer)?;
    refuse_taken_name(app, &space, Owner::User(person.user_id())).await?;
    let comes = Comes::of(app, space.id).await?;
    let shown = vec![
        format!(
            "You take the space {} out of the galaxy {}, and own it: {} offered it to you.",
            said.space,
            said.galaxy,
            visible(&said.by_user)
        ),
        format!(
            "With it come {}. You see their names once it is yours.",
            comes.text()
        ),
        "What the members of the galaxy hold in it as members ends, and so do the mounts of the \
         galaxy's volumes: the volumes and their files stay in the galaxy."
            .to_owned(),
        ENDS_WITH_A_MOVE.to_owned(),
        // Whether it has one is not theirs to know yet.
        "A notification, if it has one, is suspended, and its waiting calls are deleted."
            .to_owned(),
        "A rule of the space that is not for members of the galaxy alone goes on: look at them, \
         and at who knows its secrets, once it is yours."
            .to_owned(),
    ];
    let stored = Stored::SpaceMove {
        to: Destination::Me {
            by: offer.by_user.to_string(),
            offered_at: offer.created_at,
            comes,
        },
        galaxy: Who {
            name: said.galaxy.to_string(),
            id: galaxy.to_string(),
        },
        shown,
    };
    Ok((stored, space))
}

fn changed(what: &str) -> Error {
    Error::new(
        ErrorCode::ReviewObjectChanged,
        format!(
            "{what} changed after this review was prepared, so the review makes nothing of what \
             it shows. Prepare the change again.",
        ),
    )
}

/// The refusal of a handler as the review answers it: `what` changed, where
/// something it noted is not there any more or is another. A galaxy the
/// person may not open any more is there, and the refusal is of the person.
async fn refusal(app: &App, error: Error, what: &str, galaxy: &Who) -> Error {
    match error.code {
        ErrorCode::ConflictRevision
        | ErrorCode::RequestNotFound
        | ErrorCode::RoleNotFound
        | ErrorCode::OfferNotFound
        | ErrorCode::ReviewObjectChanged => changed(what),
        ErrorCode::GalaxyNotFound => {
            let gone = match galaxy.id.parse::<GalaxyId>() {
                Ok(id) => matches!(app.store.galaxy(id).await, Ok(None)),
                Err(_) => true,
            };
            if gone { changed(what) } else { error }
        }
        _ => error,
    }
}

/// Makes a change of a member or of the bounds, as the person, by the handler
/// of its route.
pub(super) async fn perform(
    app: &Arc<App>,
    person: Principal,
    ctx: Ctx,
    change: &Stored,
) -> Result<Done, Error> {
    let (galaxy, what, done) = match change {
        Stored::GalaxyMember {
            galaxy,
            principal_kind,
            principal,
            revision,
            was,
            role,
            names,
            member_ids: noted_members,
            bound,
            ..
        } => {
            // The handler compares the names and the new role where it uses
            // them. What else the words were made of is compared here.
            let was = was.iter().map(|role| (RoleKind::Galaxy, role));
            for (kind, role) in was.chain(names.iter().map(|role| (RoleKind::Space, role))) {
                if role_as_noted(app, kind, role).await?.is_none() {
                    return Err(changed(&format!("The role {}", visible(&role.name))));
                }
            }
            let what = format!(
                "The {} {}, the galaxy {} or the role",
                kind_word(*principal_kind),
                visible(&principal.name),
                visible(&galaxy.name)
            );
            if let Some(noted) = noted_members {
                let now = match app.store.group_by_name(&principal.name).await? {
                    Some(group) => member_ids(app, &group).await?,
                    None => return Err(changed(&what)),
                };
                if now != *noted {
                    let group = visible(&principal.name);
                    return Err(changed(&format!("Who is in the group {group}")));
                }
            }
            let of = galaxy.id.parse::<GalaxyId>().ok();
            let member = rule_principal(*principal_kind, &principal.id);
            let (Some(of), Some(member)) = (of, member) else {
                return Err(changed(&what));
            };
            if reached(app, &person, of, member).await?.noted() != *bound {
                return Err(changed(&format!(
                    "What the rules of the spaces give {}",
                    visible(&principal.name)
                )));
            }
            let caller = of_person(person, ctx, member_route(role.is_some())).map_err(error_of)?;
            let member = (
                galaxy.name.as_str(),
                kind_word(*principal_kind),
                principal.name.as_str(),
            );
            let gets = role.as_ref();
            let noted = NotedMember {
                galaxy: &galaxy.id,
                principal: &principal.id,
                role: gets.map(|role| (role.key.as_str(), role.revision.unwrap_or_default())),
            };
            let (at, noted) = (*revision, Some(&noted));
            let done = match role {
                Some(role) => put_member_noting(app, &caller, member, at, &role.name, noted).await,
                None => delete_member_noting(app, &caller, member, at, noted).await,
            };
            (galaxy, what, done)
        }
        Stored::GalaxyBounds {
            galaxy,
            revision,
            bounds,
            ..
        } => {
            let route = &types::galaxies::PUT_BOUNDS;
            let caller = of_person(person, ctx, route).map_err(error_of)?;
            let id = Some(galaxy.id.as_str());
            let done = put_bounds_noting(app, &caller, &galaxy.name, *revision, *bounds, id).await;
            let what = format!("The galaxy {}", visible(&galaxy.name));
            (galaxy, what, done)
        }
        _ => return Err(bad("this is no change of a galaxy")),
    };
    match done {
        Ok(_) => Ok(Done::Made),
        Err(error) => Err(refusal(app, error_of(error), &what, galaxy).await),
    }
}

/// Moves or offers the space of the review, as the person, by the handler of
/// the route.
pub(super) async fn perform_move(
    app: &Arc<App>,
    caller: &Caller,
    row: &Row,
    to: &Destination,
    galaxy: &Who,
) -> Result<axum::response::Response, Error> {
    let name = row.space_name.as_str();
    let shown = visible(name);
    let what = match to {
        Destination::Galaxy { .. } => {
            let galaxy = visible(&galaxy.name);
            format!("The space {shown}, the galaxy {galaxy} or who is in it")
        }
        Destination::Account(to) => {
            let to = visible(&to.name);
            format!("The space {shown}, its offer or the account {to}")
        }
        Destination::Me { .. } => format!("The space {shown} or its offer"),
    };
    let mut noted = NotedMove {
        space: row.space_id,
        revision: row.space_revision,
        galaxy: &galaxy.id,
        control: None,
        to_user: None,
        offer: None,
    };
    let done = match to {
        Destination::Galaxy {
            control,
            groups,
            roles,
            names,
        } => {
            let galaxy_roles = roles.iter().map(|role| (RoleKind::Galaxy, role));
            let space_roles = names.iter().map(|role| (RoleKind::Space, role));
            for (kind, role) in galaxy_roles.chain(space_roles) {
                if role_as_noted(app, kind, role).await?.is_none() {
                    return Err(changed(&format!("The role {}", visible(&role.name))));
                }
            }
            for noted in groups {
                let now = match noted.group.id.parse() {
                    Ok(id) => app.store.group(id).await?,
                    Err(_) => None,
                };
                let same = match now {
                    Some(group) => member_ids(app, &group).await? == noted.member_ids,
                    None => false,
                };
                if !same {
                    let group = visible(&noted.group.name);
                    return Err(changed(&format!("Who is in the group {group}")));
                }
            }
            noted.control = Some(*control);
            adopt_noting(app, caller, &galaxy.name, name, Some(&noted)).await
        }
        Destination::Account(to) => {
            noted.to_user = Some(&to.id);
            let at = (galaxy.name.as_str(), name);
            put_offer_noting(app, caller, at, &to.name, Some(&noted)).await
        }
        Destination::Me {
            by,
            offered_at,
            comes,
        } => {
            if Comes::of(app, row.space_id).await? != *comes {
                return Err(changed(&what));
            }
            noted.offer = Some((by, *offered_at));
            accept_noting(app, caller, name, Some(&noted)).await
        }
    };
    match done {
        Ok(done) => Ok(done),
        Err(error) => Err(refusal(app, error_of(error), &what, galaxy).await),
    }
}
