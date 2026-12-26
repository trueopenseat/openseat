//! No account gives more than it holds (AC-18), and the administrators stay
//! (AC-19): what an act on another account, a group or a rule checks beyond
//! the permission that opens it.

use crate::access::{self, SpaceAccess, Subject};
use crate::admin::{at_revision, not_found};
use crate::permissions::{
    Act, Holdings, Missing, Power, is_admin, may_give_galaxy, may_give_server, may_give_space,
    target_beyond, target_within,
};
use crate::{Auth, Principal, db};
use openseat_store::model::{
    AccessRule, Group, GroupWrite, Millis, Owner, Principal as RulePrincipal, RoleRow, ServerRole,
    SpaceRole,
};
use openseat_store::repo::Store;
use openseat_types::api::tokens::{ScopeEntry, TokenScope};
use openseat_types::config::ProviderConfig;
use openseat_types::id::{GalaxyId, GroupId, SpaceId, SpaceName, UserId};
use openseat_types::permissions::{Class, Kind, Perm, PermSet};
use openseat_types::{Error, ErrorCode, Result};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

/// What [`Auth::plan_group_role`] answers: the key the group holds now and
/// the row of the role asked for.
type PlannedRole = (Option<String>, Option<RoleRow>);

/// One `role.denied` event a minute for each actor.
const DENIED_WINDOW: Millis = 60_000;

/// What a credential may give to others (AC-18): the account's power within
/// the credential's scope. For a sign-in session and the word `admin` that is
/// the account's power.
impl Principal {
    /// The actor's power within its scope. The reach is not narrowed: it is
    /// a bound on what rules give and gives nothing by itself.
    pub(crate) fn giving_power(&self) -> Power {
        let mut power = access::power(&self.subject());
        let grant = self.grant();
        let covered = grant.covers(None);
        // Every account holds the account permissions, whoever gives.
        let account = PermSet::kind(Kind::Account);
        power.server = power.server & (covered | account);
        power.every_space = power.every_space & covered;
        power.admin &= grant.is_all();
        power
    }

    /// Whether the scope may decide who opens the space: it covers
    /// `space.access.manage` there and gives all the role `viewer` holds
    /// now, which opening the space to every account hands out. The second
    /// half is the rule of `PUT /access` ([`Principal::giving_in`]); that
    /// the account may give it is asked where the visibility is applied.
    pub fn may_set_who_opens(&self, space: &SpaceName) -> bool {
        let viewer = self.roles.set_of_rule_role(SpaceRole::Viewer);
        self.grant()
            .covers(Some(space))
            .contains(Perm::SpaceAccessManage)
            && may_give_space(self.giving_in(space, viewer), viewer).is_ok()
    }

    /// What of `held`, the account's permissions in the space, lies within
    /// the scope.
    pub(crate) fn giving_in(&self, space: &SpaceName, held: PermSet) -> PermSet {
        self.giving_at(Some(space), held)
    }

    /// What the actor holds in the galaxy within its scope, and may give
    /// there (GX-15, DL-8): its galaxy permissions, and what the galaxy
    /// itself gives it in its spaces, where the scope covers every space.
    pub(crate) fn giving_in_galaxy(&self, galaxy: GalaxyId) -> PermSet {
        let subject = self.subject();
        (access::galaxy_permissions(&subject, galaxy) & self.grant().covers_galaxies())
            | self.giving_at(None, access::galaxy_space_power(&subject, galaxy))
    }

    /// What of `held`, permissions of the kind `space`, the scope covers in
    /// the space, or in every space.
    fn giving_at(&self, space: Option<&SpaceName>, held: PermSet) -> PermSet {
        let mut covered = self.grant().covers(space);
        // `deploy` does not cover `space.runs.start` and still gives the
        // role `collaborator`, which holds it, as it always did.
        let deploys = self.scopes.iter().flatten().any(|entry| {
            matches!(
                entry,
                ScopeEntry::Word(TokenScope::Deploy { space: only })
                    if only.as_ref().is_none_or(|only| Some(only) == space)
            )
        });
        if deploys {
            covered = covered.with(Perm::SpaceRunsStart);
        }
        held & covered
    }
}

/// The galaxy permissions that a reach can hold back (GX-14) and the scope of
/// the credential does not cover.
fn uncovered_changes(actor: &Principal) -> PermSet {
    let changes = PermSet::kind(Kind::Galaxy).of_class(Class::Change);
    changes.difference(actor.grant().covers_galaxies())
}

/// What the account's galaxy roles give it with the power `wider` and not
/// with `now`, over its galaxies. A role that the snapshot does not have may
/// hold any change.
fn woken_in_galaxies(subject: &Subject, now: &Power, wider: &Power) -> PermSet {
    if now.reach == wider.reach {
        return PermSet::EMPTY;
    }
    if !subject.roles.knows_galaxy_roles(&subject.galaxies) {
        return PermSet::kind(Kind::Galaxy).of_class(Class::Change);
    }
    subject.galaxies.keys().fold(PermSet::EMPTY, |all, galaxy| {
        let with = |power| access::galaxy_permissions_with(power, subject, *galaxy);
        all | with(wider).difference(with(now))
    })
}

/// What is missing for the event, and what follows it in the message: the
/// role `admin` is named beside the permissions in both.
fn missing_with_admin(missing: Missing, admin: bool) -> (String, &'static str) {
    if admin {
        (format!("{missing}, admin"), " and the role `admin`")
    } else {
        (missing.to_string(), "")
    }
}

impl<S: Store + Clone + 'static> Auth<S> {
    /// What the actor holds within its scope, everywhere it holds anything.
    async fn holdings_within(&self, actor: &Principal) -> Result<Holdings> {
        let mut mine = self.holdings_of(&actor.subject()).await?;
        mine.power = actor.giving_power();
        for space in self.inner.store.list_spaces().await.map_err(db)? {
            if let Some(held) = mine.spaces.get_mut(&space.id) {
                *held = actor.giving_in(&space.name, *held);
            }
        }
        for (galaxy, held) in &mut mine.galaxies {
            *held = actor.giving_in_galaxy(*galaxy);
        }
        mine.every_galaxy = mine.every_galaxy & actor.grant().covers_galaxies();
        Ok(mine)
    }

    /// What the account holds: its power, and its permissions in each space
    /// and each galaxy where it holds any.
    pub async fn holdings(&self, user: UserId) -> Result<Holdings> {
        let subject = self.subject_of(user).await?;
        self.holdings_of(&subject).await
    }

    /// [`Auth::holdings`] of an account that somebody else acts on (AC-45):
    /// a galaxy-bound rule counts as any other. For an account that left the
    /// galaxy it gives nothing now, and all of it again when the account is
    /// back. Neither does its reach hold back what the act may wake: its
    /// spaces and galaxies are read with `woken` added to its reach. The
    /// reach in the answer is the account's own.
    async fn holdings_as_target(&self, user: UserId, woken: PermSet) -> Result<Holdings> {
        let subject = self.subject_of(user).await?;
        let own = access::power(&subject);
        let mut power = own;
        power.reach = power.reach | woken;
        let mut held = self
            .holdings_by(&subject, power, |mut rule| {
                rule.galaxy_bound = false;
                rule
            })
            .await?;
        held.power.reach = own.reach;
        held.unknown_role = !subject.roles.knows_galaxy_roles(&subject.galaxies);
        Ok(held)
    }

    async fn subject_of(&self, user: UserId) -> Result<Subject> {
        let store = &self.inner.store;
        let Some(user) = store.user(user).await.map_err(db)? else {
            return Err(not_found("user"));
        };
        crate::subject_of(store, &user, self.roles()?).await
    }

    pub(crate) async fn holdings_of(&self, subject: &Subject) -> Result<Holdings> {
        self.holdings_by(subject, access::power(subject), |rule| rule)
            .await
    }

    /// The holdings with this power, by the rules as `read` gives them.
    async fn holdings_by(
        &self,
        subject: &Subject,
        power: Power,
        read: impl Fn(AccessRule) -> AccessRule,
    ) -> Result<Holdings> {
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
                .map(&read)
                .collect();
            let held =
                access::space_permissions_with(&power, subject, &SpaceAccess::of(&space, &mine));
            if !held.is_empty() {
                spaces.insert(space.id, held);
            }
        }
        Ok(Holdings::with_power(power, subject, spaces))
    }

    /// Records the refusal (one event a minute for each actor) and answers
    /// it. `missing` is what the actor lacks: permissions, or `admin`.
    pub(crate) fn denied(
        &self,
        actor: &Principal,
        act: &str,
        target: &str,
        missing: impl std::fmt::Display,
        code: ErrorCode,
        message: String,
    ) -> Error {
        let allowed =
            self.inner
                .denied_events
                .note(&actor.user.id.to_string(), self.now(), DENIED_WINDOW, 1);
        if let Some(count) = allowed.held_back {
            self.record_denied_held_back(&actor.user.id.to_string(), count);
        }
        if allowed.record {
            self.record(self.event_by("role.denied", actor).detail(json!({
                "act": act,
                "target": target,
                "missing": missing.to_string(),
            })));
        }
        Error::new(code, message)
    }

    /// Records how many refusals of an actor a past window held back.
    fn record_denied_held_back(&self, actor: &str, count: u64) {
        self.record(
            openseat_types::event::Event::new("role.denied_suppressed", self.now())
                .detail(json!({ "actor": actor, "count": count })),
        );
    }

    /// Records the counts of refusals held back in windows that have
    /// passed. Part of [`Auth::sweep`].
    pub(crate) fn record_passed_denied_counts(&self) {
        for (actor, count) in self.inner.denied_events.passed(self.now(), DENIED_WINDOW) {
            self.record_denied_held_back(&actor, count);
        }
    }

    /// The actor holds what the server role `role` holds (AC-18). `admin` is
    /// given only by an administrator's sign-in or a credential with the word
    /// `admin`: no other entries add up to it (AC-51).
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
        let power = actor.giving_power();
        let admin = is_admin(entry) && !power.admin;
        may_give_server(&power, entry).map_err(|missing| {
            let (listed, and_role) = missing_with_admin(missing, admin);
            self.denied(
                actor,
                act,
                target,
                listed,
                ErrorCode::RoleNotHeld,
                format!(
                    "You cannot give `{}`: it holds {missing}{and_role}, which you do not hold here. Ask \
                     an administrator.",
                    entry.name
                ),
            )
        })?;
        if admin {
            return Err(self.denied(
                actor,
                act,
                target,
                "admin",
                ErrorCode::RoleNotHeld,
                format!(
                    "You cannot give `{}` with this token: only an administrator's sign-in, or a \
                     token of an administrator with the scope `admin`, gives it.",
                    entry.name
                ),
            ));
        }
        Ok(())
    }

    /// Giving these accounts the server role `role`: where its reach is
    /// wider than an account's is now, the rules the account has, in spaces
    /// the actor's scope may not name, would give more. What is added lies
    /// within the actor's reach and its scope over every space (AC-18).
    pub(crate) async fn require_widen_within(
        &self,
        actor: &Principal,
        role: &str,
        accounts: &[UserId],
        act: &str,
        target: &str,
    ) -> Result<()> {
        let Some(entry) = actor.roles.server(role) else {
            return Ok(());
        };
        let allowed = actor.giving_power().reach & actor.grant().covers(None);
        let beyond = entry.reach.difference(allowed);
        let galaxies = uncovered_changes(actor);
        if beyond.is_empty() && galaxies.is_empty() {
            return Ok(());
        }
        for id in accounts {
            if self.inner.store.user(*id).await.map_err(db)?.is_none() {
                continue;
            }
            let subject = self.subject_of(*id).await?;
            let now = access::power(&subject);
            let missing = beyond.difference(now.reach);
            if !missing.is_empty() {
                return Err(self.denied(
                    actor,
                    act,
                    target,
                    Missing(missing),
                    ErrorCode::RoleNotHeld,
                    format!(
                        "You cannot give `{}`: it widens what the rules of spaces give by \
                         {}, which you do not hold in every space. Ask an administrator.",
                        entry.name,
                        Missing(missing)
                    ),
                ));
            }
            let wider = Power {
                reach: now.reach | entry.reach,
                ..now
            };
            let missing = woken_in_galaxies(&subject, &now, &wider) & galaxies;
            if !missing.is_empty() {
                return Err(self.not_covered(actor, act, target, &entry.name, missing));
            }
        }
        Ok(())
    }

    /// DL-11 where a wider reach has many holders, or some nobody can count:
    /// the scope covers every change a reach may hold back in a galaxy.
    pub(crate) fn require_galaxies_covered(
        &self,
        actor: &Principal,
        act: &str,
        role: &str,
    ) -> Result<()> {
        let missing = uncovered_changes(actor);
        if missing.is_empty() {
            return Ok(());
        }
        Err(self.not_covered(actor, act, role, role, missing))
    }

    fn not_covered(
        &self,
        actor: &Principal,
        act: &str,
        target: &str,
        role: &str,
        missing: PermSet,
    ) -> Error {
        let missing = Missing(missing);
        self.denied(
            actor,
            act,
            target,
            missing,
            ErrorCode::RoleNotHeld,
            format!(
                "A wider reach by `{role}` may switch on what a member of a galaxy holds there: \
                 {missing}, which the token you are using does not cover. Sign in with \
                 `openseat login --admin`."
            ),
        )
    }

    /// Making these accounts members of the galaxy, by themselves or by a
    /// group: the rules of its spaces that are bound to the galaxy and name
    /// one of them, or a group of it, start to count (GX-16). The actor
    /// holds the role of each such rule in its space (DL-11). It is asked
    /// after the actor was found to hold the role it gives in the galaxy.
    pub(crate) async fn require_wake_rules(
        &self,
        actor: &Principal,
        galaxy: GalaxyId,
        joining: &[UserId],
        act: &str,
        target: &str,
    ) -> Result<()> {
        if joining.is_empty() {
            return Ok(());
        }
        let store = &self.inner.store;
        let admin = actor.giving_power().admin;
        let mine = self.holdings_within(actor).await?;
        // The rules that give more than the actor holds in their space.
        let mut beyond = Vec::new();
        for space in store.list_spaces().await.map_err(db)? {
            if space.owner != Owner::Galaxy(galaxy) {
                continue;
            }
            let here = mine.spaces.get(&space.id).copied().unwrap_or_default();
            let rules = store.list_access_rules(space.id).await.map_err(db)?;
            for rule in rules.iter().filter(|rule| rule.galaxy_bound) {
                let entry = rule.role.key().and_then(|key| actor.roles.space(&key));
                let gives = match entry {
                    Some(entry) => entry.perms,
                    None if admin => continue,
                    // Nobody can say what a role that is not known here
                    // gives: it may be all.
                    None => PermSet::kind(Kind::Space),
                };
                let missing = gives.difference(here);
                if !missing.is_empty() {
                    beyond.push((rule.principal, missing));
                }
            }
        }
        if beyond.is_empty() {
            return Ok(());
        }
        for id in joining {
            let subject = self.subject_of(*id).await?;
            if subject.roles.is_member(&subject.galaxies, galaxy) {
                continue;
            }
            let missing = beyond
                .iter()
                .filter(|(principal, _)| match principal {
                    RulePrincipal::User(user) => user == id,
                    RulePrincipal::Group(group) => subject.groups.contains(group),
                })
                .fold(PermSet::EMPTY, |all, (_, missing)| all | *missing);
            if !missing.is_empty() {
                let missing = Missing(missing);
                return Err(self.denied(
                    actor,
                    act,
                    target,
                    missing,
                    ErrorCode::RoleNotHeld,
                    format!(
                        "You cannot make `{target}` part of the galaxy: rules that count only \
                         for its members would then give {missing}, which you do not hold in \
                         every space where they do. Ask an owner of the galaxy or an \
                         administrator."
                    ),
                ));
            }
        }
        Ok(())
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
                missing,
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

    /// The actor holds in the galaxy what the galaxy role with the key
    /// `role` holds and gives there, within its scope (GX-15, DL-8). For the
    /// role that is given and for the one that is taken. The refusal does
    /// not name the galaxy: `target` is what the actor asked to change.
    ///
    /// Of a role the snapshot does not have nobody can say what it holds, so
    /// only an administrator passes, who holds what any role can. It is no
    /// check that the role exists: a role that is given is looked up before.
    pub(crate) fn require_give_galaxy(
        &self,
        actor: &Principal,
        galaxy: GalaxyId,
        role: &str,
        act: &str,
        target: &str,
    ) -> Result<()> {
        let Some(entry) = actor.roles.galaxy(role) else {
            if actor.giving_power().admin {
                return Ok(());
            }
            return Err(Error::new(
                ErrorCode::RoleNotFound,
                "The galaxy role is not known here. Try again in a few seconds; if this stays, \
                 ask an administrator to look at the roles.",
            ));
        };
        may_give_galaxy(actor.giving_in_galaxy(galaxy), entry).map_err(|missing| {
            self.denied(
                actor,
                act,
                target,
                missing,
                ErrorCode::RoleNotHeld,
                format!(
                    "You cannot give or take the galaxy role `{}`: it holds {missing}, which you \
                     do not hold in that galaxy. Ask an owner of the galaxy or an administrator.",
                    entry.name
                ),
            )
        })
    }

    /// The target holds nothing the actor does not within its scope (AC-18,
    /// AC-45).
    pub(crate) async fn require_target_within(
        &self,
        actor: &Principal,
        target: UserId,
        name: &str,
        act: Act,
        what: &str,
    ) -> Result<()> {
        let mine = self.holdings_within(actor).await?;
        // The widest reach the actor can give the account by a server role.
        let woken = mine.power.reach;
        self.require_within(actor, mine, woken, target, name, act, what)
            .await
    }

    /// The same for linking an identity. Each sign-in with it sets the
    /// account's groups of the provider, and one may have a server role of a
    /// wider reach than the actor's. Which groups the provider maps and what
    /// they hold may change after the link is made, so all that the
    /// account's reach holds back counts, whatever they are now. What the
    /// groups give now is asked by [`Auth::require_provider_groups`].
    pub(crate) async fn require_link_within(
        &self,
        actor: &Principal,
        target: UserId,
        name: &str,
        what: &str,
    ) -> Result<()> {
        let mine = self.holdings_within(actor).await?;
        let woken = PermSet::kind(Kind::Space);
        self.require_within(actor, mine, woken, target, name, Act::Identity, what)
            .await
    }

    /// Linking an identity of the provider to the account: whoever signs in
    /// with it is put into the groups that the provider's `group_map` names,
    /// and stays in them until the next sign-in there. Which of them the
    /// person is in, only the provider knows. So the actor may give what each
    /// one gives, and what becoming a member of its galaxies wakes, for the
    /// actor's own account too (AC-18, DL-10, DL-11). What the groups are
    /// given after the link is the provider's to hand out.
    pub(crate) async fn require_provider_groups(
        &self,
        actor: &Principal,
        provider: &ProviderConfig,
        target: UserId,
        name: &str,
        what: &str,
    ) -> Result<()> {
        // An administrator may give everything, a role that is not known
        // here yet included.
        if actor.giving_power().admin {
            return Ok(());
        }
        let store = &self.inner.store;
        let names: BTreeSet<&String> = provider.group_map.values().collect();
        let mut groups = Vec::new();
        for group in names {
            // A group that is absent is made at a sign-in and gives nothing
            // then. One of another source gets no member by a sign-in.
            if let Some(group) = store.group_by_name(group).await.map_err(db)?
                && group.source == provider.id
            {
                groups.push(group);
            }
        }
        let mut galaxies = BTreeSet::new();
        for group in &groups {
            let roles = store.galaxy_roles_of_group(group.id).await;
            galaxies.extend(roles.map_err(db)?.into_iter().map(|(galaxy, _)| galaxy));
        }
        let within = async {
            for group in &groups {
                self.require_group_grants(actor, group, what, name).await?;
            }
            for galaxy in galaxies {
                self.require_wake_rules(actor, galaxy, &[target], what, name)
                    .await?;
            }
            Ok(())
        };
        within.await.map_err(|mut error: Error| {
            if error.code == ErrorCode::RoleNotHeld {
                error.message = format!(
                    "Whoever signs in through `{}` is put into the groups that its `group_map` \
                     names, so linking an identity needs what those groups give. {}",
                    provider.id, error.message
                );
            }
            error
        })
    }

    /// The same against the actor's account, whatever its scope: for a
    /// token made for another account, whose scope is checked entry by
    /// entry.
    pub(crate) async fn require_target_within_account(
        &self,
        actor: &Principal,
        target: UserId,
        name: &str,
        act: Act,
        what: &str,
    ) -> Result<()> {
        let mine = self.holdings_of(&actor.subject()).await?;
        let woken = mine.power.reach;
        self.require_within(actor, mine, woken, target, name, act, what)
            .await
    }

    /// `woken` is the reach the act can bring to the target's account.
    #[allow(clippy::too_many_arguments)]
    async fn require_within(
        &self,
        actor: &Principal,
        mine: Holdings,
        woken: PermSet,
        target: UserId,
        name: &str,
        act: Act,
        what: &str,
    ) -> Result<()> {
        // Both sides of one's own account are read alike: a bound rule on it
        // is not more than the actor holds.
        let theirs = if target == actor.user.id {
            self.holdings(target).await?
        } else {
            self.holdings_as_target(target, woken).await?
        };
        if target_within(&mine, &theirs, act) {
            return Ok(());
        }
        let missing = target_beyond(&mine, &theirs, act);
        // `target_within` refuses for a permission, for `admin`, for both, or
        // for a role nobody can read.
        let admin = theirs.power.admin && !mine.power.admin;
        // The actor may hold a permission in other spaces or galaxies. One
        // text for all: which of the two it is would tell of a galaxy the
        // actor may not see.
        let where_held = match act {
            Act::Identity => {
                format!(
                    " You do not hold that, or not in every space or galaxy where `{name}` \
                     does."
                )
            }
            Act::Other => String::new(),
        };
        let (listed, message) = if missing.0.is_empty() && !admin {
            let message = format!(
                "`{name}` has a role that is not known here yet, so nobody can say what the \
                 account holds. Try again in a few seconds; if this stays, an administrator can \
                 do this."
            );
            ("an unknown role".to_owned(), message)
        } else if missing.0.is_empty() {
            let message = format!(
                "`{name}` holds more than you do here: the role `admin`. Only an administrator's \
                 sign-in, or a token of an administrator with the scope `admin`, can do this."
            );
            ("admin".to_owned(), message)
        } else {
            let (listed, role) = missing_with_admin(missing, admin);
            let message = format!(
                "`{name}` holds more than you do here: {missing}{role}.{where_held} Only someone \
                 who holds as much, such as an administrator, can do this."
            );
            (listed, message)
        };
        Err(self.denied(
            actor,
            what,
            name,
            listed,
            ErrorCode::RoleTargetExceeds,
            message,
        ))
    }

    /// Whether the account would still hold `admin` with `taken` taken
    /// away from what it holds (it leaves the groups, or a group's role is
    /// not `admin` any more).
    pub(crate) fn admin_without(&self, actor: &Principal, taken: &[GroupId]) -> bool {
        let groups: Vec<GroupId> = actor
            .groups
            .iter()
            .map(|g| g.id)
            .filter(|g| !taken.contains(g))
            .collect();
        access::power(&Subject::new(
            actor.user.id,
            actor.role,
            groups,
            std::sync::Arc::clone(&actor.galaxies),
            std::sync::Arc::clone(&actor.roles),
        ))
        .admin
    }

    /// DB-37 extended: an account that holds `admin` is not made to leave it
    /// by its own act (its own role, leaving a group, a group's role, its last
    /// identity of a provider whose groups give it).
    pub(crate) fn lockout_error() -> Error {
        Error::new(
            ErrorCode::UserSelfLockout,
            "An administrator cannot disable, demote or delete their own account. Ask another \
             administrator to make this change.",
        )
    }

    /// A change of a group's members (AC-18, AC-50, DB-37): each member added
    /// or removed holds nothing the actor does not, the actor may give the
    /// group's role, the set of each rule that names the group in its space
    /// and the group's role in each of its galaxies, and what becoming a
    /// member of those wakes, and an administrator does not leave `admin` by
    /// leaving a group that gives it.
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
            && !self.admin_without(actor, &[group.id])
        {
            return Err(Self::lockout_error());
        }
        self.require_group_grants(actor, group, "group.members", &group.name)
            .await?;
        let joining: Vec<UserId> = members
            .iter()
            .copied()
            .filter(|id| !now.contains(id))
            .collect();
        for (galaxy, _) in store.galaxy_roles_of_group(group.id).await.map_err(db)? {
            self.require_wake_rules(actor, galaxy, &joining, "group.members", &group.name)
                .await?;
        }
        let held = store
            .group_server_roles()
            .await
            .map_err(db)?
            .into_iter()
            .find(|(id, _)| *id == group.id);
        if let Some((_, key)) = held {
            self.require_widen_within(actor, &key, &joining, "group.members", &group.name)
                .await?;
        }
        for (id, name) in &changed {
            self.require_target_within(actor, *id, name, Act::Other, "group.members")
                .await?;
        }
        Ok(())
    }

    /// Each member of a group about to be made is held to what adding one
    /// to a group is held to (AC-18). An id of no account fails the write.
    pub(crate) async fn require_new_members(
        &self,
        actor: &Principal,
        members: &[UserId],
    ) -> Result<()> {
        for id in members {
            if let Some(user) = self.inner.store.user(*id).await.map_err(db)? {
                self.require_target_within(actor, user.id, &user.name, Act::Other, "group.members")
                    .await?;
            }
        }
        Ok(())
    }

    /// The actor may give what the group gives its members: its server
    /// role, the role of each rule that names it, in that space, and its role
    /// in each galaxy it is a member of (DL-10). `target` is what the actor
    /// asked to change.
    async fn require_group_grants(
        &self,
        actor: &Principal,
        group: &Group,
        what: &str,
        target: &str,
    ) -> Result<()> {
        let store = &self.inner.store;
        let held = store
            .group_server_roles()
            .await
            .map_err(db)?
            .into_iter()
            .find(|(id, _)| *id == group.id)
            .map(|(_, key)| key);
        if let Some(role) = held.as_deref().and_then(ServerRole::parse) {
            self.require_give_server(actor, role, what, target)?;
        }
        for (galaxy, role) in store.galaxy_roles_of_group(group.id).await.map_err(db)? {
            self.require_give_galaxy(actor, galaxy, &role, what, target)?;
        }
        // The rules that name the group, in their spaces. A galaxy-bound
        // one is checked also where the group has no role in the galaxy: it
        // counts for each member of the group who has one.
        let mine = self.holdings_within(actor).await?;
        for space in store.list_spaces().await.map_err(db)? {
            for rule in store.list_access_rules(space.id).await.map_err(db)? {
                if rule.principal == RulePrincipal::Group(group.id) {
                    let here = mine
                        .spaces
                        .get(&space.id)
                        .copied()
                        .unwrap_or(PermSet::EMPTY);
                    self.require_give_space(actor, here, rule.role, what, target)?;
                }
            }
        }
        Ok(())
    }

    /// A delete of a group: the checks of removing every member, and those of
    /// the group's role, rules and galaxies, which go also where it has no
    /// member (AC-18). Deleting a group takes what it gives away, as leaving
    /// it does: an administrator who holds `admin` only through it keeps it.
    pub(crate) async fn require_group_delete(
        &self,
        actor: &Principal,
        group: &Group,
    ) -> Result<()> {
        if crate::access::holds_admin(&actor.subject())
            && actor.groups.iter().any(|g| g.id == group.id)
            && !self.admin_without(actor, &[group.id])
        {
            return Err(Self::lockout_error());
        }
        self.require_group_grants(actor, group, "group.delete", &group.name)
            .await?;
        let store = &self.inner.store;
        for user in store.list_group_members(group.id).await.map_err(db)? {
            self.require_target_within(actor, user.id, &user.name, Act::Other, "group.delete")
                .await?;
        }
        Ok(())
    }

    /// Every check of giving a group (or a group about to be made) a server
    /// role by name, or none: nothing is written. Answers the key the group
    /// holds now and the row of the role asked for.
    async fn plan_group_role(
        &self,
        actor: &Principal,
        target: &str,
        group: Option<GroupId>,
        role: Option<&str>,
    ) -> Result<PlannedRole> {
        let store = &self.inner.store;
        let held = match group {
            None => None,
            Some(group) => store
                .group_server_roles()
                .await
                .map_err(db)?
                .into_iter()
                .find(|(id, _)| *id == group)
                .map(|(_, key)| key),
        };
        // The role now held, and the role asked for, each by what the actor
        // may give: neither goes beyond what the actor holds.
        if let Some(key) = &held {
            if let Some(role) = ServerRole::parse(key) {
                self.require_give_server(actor, role, "group.role", target)?;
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
                self.require_give_server(actor, parsed, "group.role", target)?;
                Some(row)
            }
        };
        // DB-37: nobody makes themselves lose `admin` through a group.
        let loses = held.as_deref() == Some("admin")
            && new.as_ref().is_none_or(|row| row.key != "admin")
            && group.is_some_and(|group| actor.groups.iter().any(|g| g.id == group))
            && crate::access::holds_admin(&actor.subject())
            && !group.is_some_and(|group| self.admin_without(actor, &[group]));
        if loses {
            return Err(Self::lockout_error());
        }
        Ok((held, new))
    }

    /// Whether the group holds a role other than the one named (or none).
    pub async fn group_role_differs(&self, group: GroupId, role: Option<&str>) -> Result<bool> {
        let store = &self.inner.store;
        let held = store
            .group_server_roles()
            .await
            .map_err(db)?
            .into_iter()
            .find(|(id, _)| *id == group)
            .map(|(_, key)| key);
        let wanted = match role {
            None => None,
            Some(name) => store
                .role_by_name(openseat_types::permissions::RoleKind::Server, name)
                .await
                .map_err(db)?
                .map(|row| row.key),
        };
        // A name that is no role differs: the plan refuses it.
        Ok(match (role, &wanted) {
            (Some(_), None) => true,
            _ => held != wanted,
        })
    }

    /// Makes a group and gives it a server role by name: the role is
    /// checked first, and the group, its members and the role are written
    /// in one transaction, so a refused request leaves no group behind.
    pub async fn create_group_with_role(
        &self,
        actor: &Principal,
        name: &str,
        members: &[UserId],
        role: Option<&str>,
    ) -> Result<Group> {
        crate::admin::require(actor, openseat_types::permissions::Perm::ServerGroupsManage)?;
        if role.is_none() {
            return self.create_group(actor, name, members).await;
        }
        self.require_roles_readable_everywhere(actor).await?;
        crate::admin::check_name("group", name)?;
        let planned = self.plan_group_role(actor, name, None, role).await?;
        self.require_new_members(actor, members).await?;
        self.not_a_provider_group_name(name)?;
        let now = self.now();
        let group = Group {
            id: GroupId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            name: name.to_owned(),
            source: openseat_store::model::LOCAL_SOURCE.to_owned(),
        };
        self.write_group_with_role(actor, group, true, members, planned)
            .await
    }

    /// Writes a group's row, members and server role in one transaction,
    /// after every check of each was made, and records what was done.
    async fn write_group_with_role(
        &self,
        actor: &Principal,
        mut group: Group,
        create: bool,
        members: &[UserId],
        (held, new): PlannedRole,
    ) -> Result<Group> {
        if let Some(row) = &new {
            self.require_widen_within(actor, &row.key, members, "group.role", &group.name)
                .await?;
        }
        let written = self
            .inner
            .store
            .write_group(GroupWrite {
                group: &group,
                create,
                members: Some(members),
                role: Some(new.as_ref().map(|row| (row.key.as_str(), row.revision))),
            })
            .await
            .map_err(db)?;
        group.revision = written.revision;
        // The roles first: nothing between the write and their load may end
        // the call. A load that fails is answered after the events.
        let loaded = match written.access_revision {
            Some(access_revision) => self.roles_changed(access_revision).await,
            None => Ok(()),
        };
        self.inner.cache.invalidate_groups();
        let kind = if create {
            "group.created"
        } else {
            "group.updated"
        };
        self.record(
            self.event_by(kind, actor)
                .detail(json!({ "group": group.name, "members": members.len() })),
        );
        self.record_group_role(actor, &group.name, held, new.as_ref())
            .await;
        loaded?;
        Ok(group)
    }

    /// The event of a group's change of role: from the key `held` to `new`.
    /// The change is written, so an old name that cannot be read is left
    /// out and the event is recorded.
    async fn record_group_role(
        &self,
        actor: &Principal,
        group: &str,
        held: Option<String>,
        new: Option<&RoleRow>,
    ) {
        let old_name = match &held {
            Some(key) => self
                .inner
                .store
                .role(openseat_types::permissions::RoleKind::Server, key)
                .await
                .ok()
                .flatten()
                .map(|r| r.name),
            None => None,
        };
        self.record(self.event_by("group.role_changed", actor).detail(json!({
            "group": group,
            "role_old": { "key": held, "name": old_name },
            "role_new": {
                "key": new.map(|r| r.key.clone()),
                "name": new.map(|r| r.name.clone()),
            },
        })));
    }

    /// Changes a group's name, members and role. Every check of each part
    /// is made before anything is written, and what is changed is written
    /// in one transaction, so a refusal or a failure changes nothing. A
    /// part that is not changed is not written: a provider's group, whose
    /// name and members are the provider's, can still be given a role.
    pub async fn update_group_with_role(
        &self,
        actor: &Principal,
        group: GroupId,
        revision: i64,
        name: &str,
        members: &[UserId],
        role: Option<Option<&str>>,
    ) -> Result<Group> {
        crate::admin::require(actor, openseat_types::permissions::Perm::ServerGroupsManage)?;
        let store = &self.inner.store;
        let Some(stored) = store.group(group).await.map_err(db)? else {
            return Err(not_found("group"));
        };
        at_revision(stored.revision, revision)?;
        let mut now: Vec<UserId> = store
            .list_group_members(group)
            .await
            .map_err(db)?
            .into_iter()
            .map(|u| u.id)
            .collect();
        let mut wanted = members.to_vec();
        now.sort();
        wanted.sort();
        wanted.dedup();
        let part_changed = stored.name != name || now != wanted;
        let role_changed = match role {
            None => false,
            Some(role) => self.group_role_differs(group, role).await?,
        };
        if part_changed {
            crate::admin::check_name("group", name)?;
            crate::admin::require_local_group(&stored)?;
            self.check_member_change(actor, &stored, members).await?;
            if stored.name != name {
                self.not_a_provider_group_name(name)?;
            }
        }
        let mut planned = None;
        if role_changed {
            self.require_roles_readable_everywhere(actor).await?;
            planned = Some(
                self.plan_group_role(actor, &stored.name, Some(group), role.flatten())
                    .await?,
            );
        }
        match planned {
            Some(planned) if part_changed => {
                let mut group = stored;
                group.name = name.to_owned();
                group.updated_at = self.now();
                self.write_group_with_role(actor, group, false, members, planned)
                    .await
            }
            Some(_) => {
                self.set_group_role(actor, group, revision, role.flatten())
                    .await
            }
            None if part_changed => {
                self.update_group(actor, group, revision, name, members)
                    .await
            }
            None => Ok(stored),
        }
    }

    /// Whether the actor could give the group this server role, or take the
    /// one it has away: every refusal of [`Auth::set_group_role`] but that
    /// of the revision, and nothing written. Answers the role asked for.
    pub async fn check_group_role(
        &self,
        actor: &Principal,
        group: GroupId,
        role: Option<&str>,
    ) -> Result<Option<RoleRow>> {
        let (_, (_, new)) = self.planned_group_role(actor, group, None, role).await?;
        Ok(new)
    }

    async fn planned_group_role(
        &self,
        actor: &Principal,
        group: GroupId,
        revision: Option<i64>,
        role: Option<&str>,
    ) -> Result<(Group, PlannedRole)> {
        crate::admin::require(actor, openseat_types::permissions::Perm::ServerGroupsManage)?;
        self.require_roles_readable_everywhere(actor).await?;
        let store = &self.inner.store;
        let Some(stored) = store.group(group).await.map_err(db)? else {
            return Err(not_found("group"));
        };
        if let Some(revision) = revision {
            at_revision(stored.revision, revision)?;
        }
        let (held, new) = self
            .plan_group_role(actor, &stored.name, Some(group), role)
            .await?;
        if let Some(row) = &new {
            let members: Vec<UserId> = store
                .list_group_members(group)
                .await
                .map_err(db)?
                .into_iter()
                .map(|u| u.id)
                .collect();
            self.require_widen_within(actor, &row.key, &members, "group.role", &stored.name)
                .await?;
        }
        Ok((stored, (held, new)))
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
        let (stored, (held, new)) = self
            .planned_group_role(actor, group, Some(revision), role)
            .await?;
        let store = &self.inner.store;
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
        let loaded = self.roles_changed(written.access_revision).await;
        self.inner.cache.invalidate_groups();
        self.record_group_role(actor, &stored.name, held, new.as_ref())
            .await;
        loaded?;
        let mut group = stored;
        group.revision = written.revision;
        Ok(group)
    }
}
