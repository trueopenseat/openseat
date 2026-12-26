//! Who the entries of a space's mail lists name, worked out when a mail is
//! sent (C10), not when the run ended.
//!
//! `owner` is the space's owner; for a space that a galaxy owns, the accounts
//! that are owners of the galaxy themselves, not through a group (GX-21).
//! `collaborators` and `viewers` are the users the space's access rules name
//! with that role, directly or through a group, by
//! [`access::named_permissions`]: a galaxy-bound rule names a member of the
//! galaxy only. The accounts that are members of the galaxy themselves are
//! listed by the space role of their galaxy role, as if a rule named them; a
//! group that is a member puts nobody on a list. Being an `admin`, or a space
//! visible to all users or public, makes nobody a recipient. Only enabled
//! accounts with a valid address that have not switched mail off are named,
//! and, when the operator asks for it (`email.verified_addresses_only`), only
//! at a verified address.
//!
//! The mail about a commit that following gave up on goes to the person
//! who set up following, while they may still deploy to the space: as an
//! `admin` too.

use crate::access::{self, SpaceAccess, Subject};
use crate::db;
use crate::permissions::{RoleSnapshot, RoleView, held_galaxies};
use openseat_store::model::{AccessRule, Owner, Principal, ServerRole, Space, User};
use openseat_store::repo::Store;
use openseat_types::Result;
use openseat_types::id::{GroupId, SpaceId, UserId};
use openseat_types::mail::{Address, MailRole, Recipient};
use openseat_types::permissions::{Perm, PermSet};
use openseat_types::ports::{PortFuture, Recipients};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// [`Recipients`] over the Hub's database.
pub struct StoreRecipients<S> {
    store: Arc<S>,
    unverified: bool,
    roles: Option<RoleView>,
}

impl<S: Store> StoreRecipients<S> {
    /// Names users at verified addresses only.
    pub fn new(store: Arc<S>) -> Self {
        Self {
            store,
            unverified: false,
            roles: None,
        }
    }

    /// Decides by the snapshot of the roles of `roles`; without it, by the
    /// seeded roles.
    pub fn with_roles(mut self, roles: RoleView) -> Self {
        self.roles = Some(roles);
        self
    }

    fn snapshot(&self) -> Result<Arc<RoleSnapshot>> {
        match &self.roles {
            Some(view) => view.snapshot(),
            None => Ok(RoleSnapshot::seeded()),
        }
    }

    /// With `true`, names users at addresses that are not verified too.
    pub fn with_unverified(mut self, unverified: bool) -> Self {
        self.unverified = unverified;
        self
    }

    /// The user as a recipient, if they may get mail.
    fn recipient(&self, user: &User) -> Option<Recipient> {
        if user.disabled || user.mail_off || !(user.email_verified || self.unverified) {
            return None;
        }
        let address = Address::parse(user.email.as_deref()?).ok()?;
        Some(Recipient {
            user: user.id,
            address,
        })
    }

    async fn resolve_now(&self, space: SpaceId, role: MailRole) -> Result<Vec<Recipient>> {
        let Some(space) = self.store.space(space).await.map_err(db)? else {
            return Ok(Vec::new());
        };
        let rules = self.store.list_access_rules(space.id).await.map_err(db)?;
        self.resolve_in(&space, &rules, role).await
    }

    /// The recipients in a space whose row and rules were read.
    async fn resolve_in(
        &self,
        space: &Space,
        rules: &[AccessRule],
        role: MailRole,
    ) -> Result<Vec<Recipient>> {
        // The accounts that are members of the space's galaxy themselves,
        // each with its role.
        let mut members: BTreeMap<UserId, String> = BTreeMap::new();
        let mut owners: BTreeSet<UserId> = BTreeSet::new();
        match space.owner {
            Owner::User(owner) => {
                owners.insert(owner);
            }
            Owner::Galaxy(galaxy) => {
                for member in self.store.galaxy_members(galaxy).await.map_err(db)? {
                    let Principal::User(id) = member.principal else {
                        continue;
                    };
                    if member.direct_owner {
                        owners.insert(id);
                    }
                    members.insert(id, member.role);
                }
            }
            // Nobody this release knows owns the space.
            Owner::Unknown => {}
        }
        let mut found: Vec<(String, Recipient)> = Vec::new();
        if role == MailRole::Owner {
            for owner in self.accounts(&owners).await? {
                // An owner whose server role this release does not know has
                // no access here, so it gets no mail as an owner.
                if owner.role != ServerRole::Unknown
                    && let Some(recipient) = self.recipient(&owner)
                {
                    found.push((owner.name, recipient));
                }
            }
            return Ok(by_name(found));
        }
        // Every account a rule or the galaxy names, with the groups through
        // which a rule does.
        let mut named: BTreeMap<UserId, User> = BTreeMap::new();
        let mut groups: BTreeMap<UserId, Vec<GroupId>> = BTreeMap::new();
        let mut ids: BTreeSet<UserId> = members.keys().copied().collect();
        for rule in rules {
            match rule.principal {
                Principal::User(id) => {
                    ids.insert(id);
                }
                Principal::Group(group) => {
                    for member in self.store.list_group_members(group).await.map_err(db)? {
                        groups.entry(member.id).or_default().push(group);
                        named.insert(member.id, member);
                    }
                }
            }
        }
        // An owner is the entry `owner`, not one of the others.
        ids.retain(|id| !named.contains_key(id) && !owners.contains(id));
        for user in self.accounts(&ids).await? {
            named.insert(user.id, user);
        }
        named.retain(|id, _| !owners.contains(id));
        // The lists split by `space.deploy`: what the rules give an
        // account within its reach decides which list it is on.
        let roles = self.snapshot()?;
        let wanted = |held: PermSet| match role {
            MailRole::Collaborators => held.contains(Perm::SpaceDeploy),
            MailRole::Viewers => !held.is_empty() && !held.contains(Perm::SpaceDeploy),
            MailRole::Owner => false,
        };
        let access = SpaceAccess::of(space, rules);
        for user in named.values() {
            let Some(recipient) = self.recipient(user) else {
                continue;
            };
            let member = members.get(&user.id);
            let galaxies = match (space.owner, member) {
                (Owner::Galaxy(galaxy), Some(key)) => held_galaxies(vec![(galaxy, key.clone())]),
                _ => Arc::default(),
            };
            let groups = groups.remove(&user.id).unwrap_or_default();
            let known = Subject::new(user.id, user.role, groups, galaxies, roles.clone());
            let held = self.listed_in(known, user, &access).await?;
            if wanted(held) {
                found.push((user.name.clone(), recipient));
            }
        }
        Ok(by_name(found))
    }

    /// What puts the account on a list of the space: what the rules give it
    /// by name, and what its own role in the galaxy gives, within its reach.
    /// `known` is the account with the groups that a rule names and with its
    /// own role in the galaxy only.
    ///
    /// The store is asked for the rest of its groups and galaxy roles only
    /// where they may change the answer: the reach of its own server role
    /// does not cover what it is given, or a rule waits for a membership
    /// that is not its own. A galaxy has up to 1,000 members, and nearly all
    /// are decided without.
    async fn listed_in(
        &self,
        known: Subject,
        user: &User,
        space: &SpaceAccess<'_>,
    ) -> Result<PermSet> {
        let own = match space.owner {
            Owner::Galaxy(galaxy) => known.roles.galaxy_space_set(&known.galaxies, galaxy),
            Owner::User(_) | Owner::Unknown => PermSet::EMPTY,
        };
        let rules_give = |subject: &Subject, member: bool| {
            subject
                .roles
                .rules_set(subject.user_id, &subject.groups, member, space.rules)
        };
        // All that the rules can give, were the account a member.
        let most = rules_give(&known, true) | own;
        let waits = match space.owner {
            Owner::Galaxy(galaxy) => {
                !known.roles.is_member(&known.galaxies, galaxy)
                    && most != rules_give(&known, false) | own
            }
            Owner::User(_) | Owner::Unknown => false,
        };
        if !waits && access::power(&known).reach.is_superset(most) {
            return Ok(access::named_permissions(&known, space) | own);
        }
        let full = crate::subject_of(self.store.as_ref(), user, known.roles.clone()).await?;
        Ok(access::named_permissions(&full, space) | (own & access::power(&full).reach))
    }

    /// The accounts of these ids that there are, by one question to the
    /// store.
    async fn accounts(&self, ids: &BTreeSet<UserId>) -> Result<Vec<User>> {
        let Some(first) = ids.first() else {
            return Ok(Vec::new());
        };
        if ids.len() == 1 {
            let user = self.store.user(*first).await.map_err(db)?;
            return Ok(user.into_iter().collect());
        }
        let mut users = self.store.list_users().await.map_err(db)?;
        users.retain(|user| ids.contains(&user.id));
        Ok(users)
    }

    /// The source owner, if they may still deploy to the space, by the
    /// same rule as following ([`crate::follow`]): an `admin` too.
    async fn source_owner_now(&self, space: SpaceId, user: UserId) -> Result<Option<Recipient>> {
        let Some(space) = self.store.space(space).await.map_err(db)? else {
            return Ok(None);
        };
        let Some(user) = self.store.user(user).await.map_err(db)? else {
            return Ok(None);
        };
        let subject = crate::subject_of(self.store.as_ref(), &user, self.snapshot()?).await?;
        let rules = self.store.list_access_rules(space.id).await.map_err(db)?;
        let held = access::space_permissions(&subject, &SpaceAccess::of(&space, &rules));
        if !held.contains(Perm::SpaceDeploy) {
            return Ok(None);
        }
        Ok(self.recipient(&user))
    }

    /// A listed address gets no mail when it is the address of an
    /// account that switched mail off or is disabled ([`Address::same_as`]).
    async fn wants_mail_now(&self, address: &Address) -> Result<bool> {
        let users = self.store.list_users().await.map_err(db)?;
        Ok(!users.iter().any(|user| {
            (user.mail_off || user.disabled)
                && user
                    .email
                    .as_deref()
                    .is_some_and(|email| address.same_as(email))
        }))
    }
}

/// The recipients in the order of the names of their accounts.
fn by_name(mut found: Vec<(String, Recipient)>) -> Vec<Recipient> {
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found.into_iter().map(|(_, recipient)| recipient).collect()
}

impl<S: Store> Recipients for StoreRecipients<S> {
    fn resolve<'a>(
        &'a self,
        space: SpaceId,
        role: MailRole,
    ) -> PortFuture<'a, Result<Vec<Recipient>>> {
        Box::pin(self.resolve_now(space, role))
    }

    fn wants_mail<'a>(&'a self, address: &'a Address) -> PortFuture<'a, Result<bool>> {
        Box::pin(self.wants_mail_now(address))
    }

    fn source_owner<'a>(
        &'a self,
        space: SpaceId,
        user: UserId,
    ) -> PortFuture<'a, Result<Option<Recipient>>> {
        Box::pin(self.source_owner_now(space, user))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::named_permissions;
    use crate::testing::*;
    use openseat_store::model::{Principal as RulePrincipal, SpaceRole};
    use openseat_store::repo::{MailRepo, UserRepo};
    use openseat_types::id::GalaxyId;
    use openseat_types::project::Visibility;

    async fn with_address(hub: &Hub, name: &str, role: ServerRole) -> User {
        let mut user = hub.user(name, role).await;
        user.email = Some(format!("{name}@example.com"));
        hub.store.update_user(&user).await.unwrap()
    }

    fn names(found: &[Recipient]) -> Vec<String> {
        found.iter().map(|r| r.address.local().to_owned()).collect()
    }

    #[tokio::test]
    async fn an_owner_whose_server_role_this_release_does_not_know_gets_no_owner_mail() {
        use openseat_store::testing_roles::{self, KeyAt};
        let hub = hub().await;
        let owner = with_address(&hub, "olga", ServerRole::Publisher).await;
        let space = hub.space("report", &owner, Visibility::Private).await;
        let recipients = StoreRecipients::new(Arc::new(hub.store.clone()));
        assert_eq!(
            names(&recipients.resolve(space.id, MailRole::Owner).await.unwrap()),
            ["olga"]
        );
        testing_roles::write_key(&hub.store, KeyAt::User(owner.id), "galaxy-role")
            .await
            .unwrap();
        assert!(
            recipients
                .resolve(space.id, MailRole::Owner)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn the_source_owner_is_named_while_they_may_deploy_admins_too() {
        let hub = hub().await;
        let owner = with_address(&hub, "owner", ServerRole::Publisher).await;
        let collaborator = with_address(&hub, "collaborator", ServerRole::Publisher).await;
        let reader = with_address(&hub, "reader", ServerRole::Publisher).await;
        let stranger = with_address(&hub, "stranger", ServerRole::Publisher).await;
        let admin = with_address(&hub, "admin", ServerRole::Admin).await;
        let quiet = with_address(&hub, "quiet", ServerRole::Admin).await;
        hub.store
            .set_mail_off(quiet.id, true, hub.now())
            .await
            .unwrap();
        let space = hub.space("report", &owner, Visibility::Private).await;
        hub.grant(
            &space,
            RulePrincipal::User(collaborator.id),
            SpaceRole::Collaborator,
        )
        .await;
        hub.grant(&space, RulePrincipal::User(reader.id), SpaceRole::Viewer)
            .await;
        let recipients = StoreRecipients::new(Arc::new(hub.store.clone()));
        let named = |user: UserId| recipients.source_owner(space.id, user);
        let local = |found: Option<Recipient>| found.map(|r| r.address.local().to_owned());
        assert_eq!(
            local(named(owner.id).await.unwrap()).as_deref(),
            Some("owner")
        );
        assert_eq!(
            local(named(collaborator.id).await.unwrap()).as_deref(),
            Some("collaborator")
        );
        // An administrator with no role on the space.
        assert_eq!(
            local(named(admin.id).await.unwrap()).as_deref(),
            Some("admin")
        );
        assert_eq!(named(reader.id).await.unwrap(), None);
        assert_eq!(named(stranger.id).await.unwrap(), None);
        assert_eq!(named(quiet.id).await.unwrap(), None);
    }

    #[tokio::test]
    async fn roles_name_the_users_of_the_rules_and_only_those_who_take_mail() {
        let hub = hub().await;
        let owner = with_address(&hub, "olga", ServerRole::Publisher).await;
        let carl = with_address(&hub, "carl", ServerRole::Publisher).await;
        let vera = with_address(&hub, "vera", ServerRole::Publisher).await;
        let gina = with_address(&hub, "gina", ServerRole::Publisher).await;
        let gus = with_address(&hub, "gus", ServerRole::Publisher).await;
        // A collaborator by rule whose server role is viewer is a viewer.
        let rita = with_address(&hub, "rita", ServerRole::Viewer).await;
        let admin = with_address(&hub, "ada", ServerRole::Admin).await;
        let nobody = hub.user("noel", ServerRole::Publisher).await;
        let mut off = with_address(&hub, "otto", ServerRole::Publisher).await;
        off = hub
            .store
            .set_mail_off(off.id, true, hub.now())
            .await
            .unwrap();
        let mut gone = with_address(&hub, "dora", ServerRole::Publisher).await;
        gone.disabled = true;
        hub.store.update_user(&gone).await.unwrap();
        // An address the provider did not say it verified.
        let mut unsure = with_address(&hub, "uma", ServerRole::Publisher).await;
        unsure.email_verified = false;
        let unsure = hub.store.update_user(&unsure).await.unwrap();
        let mut bad = with_address(&hub, "bea", ServerRole::Publisher).await;
        bad.email = Some("bea@@example.com".into());
        hub.store.update_user(&bad).await.unwrap();

        let space = hub.space("report", &owner, Visibility::AllUsers).await;
        let group = hub.group("readers", &[&gina, &gus, &off, &gone]).await;
        hub.grant(
            &space,
            RulePrincipal::User(carl.id),
            SpaceRole::Collaborator,
        )
        .await;
        hub.grant(
            &space,
            RulePrincipal::User(rita.id),
            SpaceRole::Collaborator,
        )
        .await;
        hub.grant(&space, RulePrincipal::User(vera.id), SpaceRole::Viewer)
            .await;
        hub.grant(&space, RulePrincipal::User(nobody.id), SpaceRole::Viewer)
            .await;
        hub.grant(&space, RulePrincipal::User(bad.id), SpaceRole::Viewer)
            .await;
        hub.grant(&space, RulePrincipal::User(unsure.id), SpaceRole::Viewer)
            .await;
        hub.grant(&space, RulePrincipal::Group(group.id), SpaceRole::Viewer)
            .await;
        // The owner named as a viewer is still only the owner.
        hub.grant(&space, RulePrincipal::User(owner.id), SpaceRole::Viewer)
            .await;
        // Gus is a viewer through the group and a collaborator by name.
        hub.grant(&space, RulePrincipal::User(gus.id), SpaceRole::Collaborator)
            .await;
        let _ = admin;

        let recipients = StoreRecipients::new(Arc::new(hub.store.clone()));
        let of = |role| recipients.resolve(space.id, role);
        assert_eq!(names(&of(MailRole::Owner).await.unwrap()), ["olga"]);
        assert_eq!(
            names(&of(MailRole::Collaborators).await.unwrap()),
            ["carl", "gus"]
        );
        assert_eq!(
            names(&of(MailRole::Viewers).await.unwrap()),
            ["gina", "rita", "vera"]
        );
        // The operator may allow addresses that are not verified.
        let lenient = StoreRecipients::new(Arc::new(hub.store.clone())).with_unverified(true);
        assert_eq!(
            names(&lenient.resolve(space.id, MailRole::Viewers).await.unwrap()),
            ["gina", "rita", "uma", "vera"]
        );

        // An owner who switched mail off gets none; a space that is gone
        // names nobody.
        hub.store
            .set_mail_off(owner.id, true, hub.now())
            .await
            .unwrap();
        assert!(of(MailRole::Owner).await.unwrap().is_empty());
        assert!(
            recipients
                .resolve(SpaceId::new(), MailRole::Viewers)
                .await
                .unwrap()
                .is_empty()
        );

        // A listed address of a user who switched mail off, or whose
        // account is disabled, gets none, whatever the case of its letters.
        let listed = |a: &str| Address::parse(a).unwrap();
        assert!(
            !recipients
                .wants_mail(&listed("Otto@Example.com"))
                .await
                .unwrap()
        );
        assert!(
            !recipients
                .wants_mail(&listed("DORA@example.com"))
                .await
                .unwrap()
        );
        assert!(
            recipients
                .wants_mail(&listed("carl@example.com"))
                .await
                .unwrap()
        );
        assert!(
            recipients
                .wants_mail(&listed("x@example.com"))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn the_mail_lists_of_a_galaxys_space() {
        let hub = hub().await;
        let owner = with_address(&hub, "pub-owner", ServerRole::Publisher).await;
        let plain = with_address(&hub, "pub-plain", ServerRole::Publisher).await;
        let bound = with_address(&hub, "bound", ServerRole::Publisher).await;
        let member = with_address(&hub, "member", ServerRole::Publisher).await;
        let reader = with_address(&hub, "reader", ServerRole::Publisher).await;
        let team = hub.group("team", &[&member]).await;
        // The space as it is when a galaxy owns it; the accounts of the
        // bound rules are in no galaxy. No row is stored.
        let mut space = hub.space("ingest", &owner, Visibility::AllUsers).await;
        space.owner = Owner::Galaxy(GalaxyId::new());
        let rule = |principal, role, galaxy_bound| AccessRule {
            created_at: 0,
            space_id: space.id,
            principal,
            role,
            galaxy_bound,
        };
        let (viewer, collaborator) = (SpaceRole::Viewer, SpaceRole::Collaborator);
        let rules = [
            rule(RulePrincipal::User(plain.id), collaborator, false),
            rule(RulePrincipal::User(reader.id), viewer, false),
            rule(RulePrincipal::User(bound.id), collaborator, true),
            rule(RulePrincipal::Group(team.id), viewer, true),
        ];
        let recipients = StoreRecipients::new(Arc::new(hub.store.clone()));
        let listed = async |space: &Space, rules: &[AccessRule], role| {
            names(&recipients.resolve_in(space, rules, role).await.unwrap())
        };
        assert!(listed(&space, &rules, MailRole::Owner).await.is_empty());
        assert_eq!(
            listed(&space, &rules, MailRole::Collaborators).await,
            ["pub-plain"]
        );
        assert_eq!(listed(&space, &rules, MailRole::Viewers).await, ["reader"]);

        // The same rules unbound name their accounts, so it is the bond
        // that left them out. An owner this release does not know is like
        // a galaxy.
        let unbound = rules.clone().map(|rule| AccessRule {
            galaxy_bound: false,
            ..rule
        });
        space.owner = Owner::Unknown;
        assert!(listed(&space, &unbound, MailRole::Owner).await.is_empty());
        assert_eq!(
            listed(&space, &unbound, MailRole::Collaborators).await,
            ["bound", "pub-plain"]
        );
        assert_eq!(
            listed(&space, &unbound, MailRole::Viewers).await,
            ["member", "reader"]
        );
    }

    /// A private space of another account with these rules.
    fn private(rules: &[AccessRule]) -> SpaceAccess<'_> {
        SpaceAccess {
            owner: Owner::User(UserId::new()),
            visibility: Visibility::Private,
            rules,
        }
    }

    #[test]
    fn a_named_role_ignores_ownership_and_the_admin_role() {
        use openseat_store::model::AccessRule;
        let user = UserId::new();
        let group = GroupId::new();
        let rule = |principal, role| AccessRule {
            created_at: 0,
            space_id: SpaceId::new(),
            principal,
            role,
            galaxy_bound: false,
        };
        let rules = [
            rule(RulePrincipal::Group(group), SpaceRole::Viewer),
            rule(RulePrincipal::User(user), SpaceRole::Collaborator),
        ];
        // What the rules name for the account, as the seeded roles give it.
        let seeded = |key: &str| {
            crate::permissions::RoleSnapshot::seeded()
                .space(key)
                .map(|entry| entry.perms)
                .unwrap()
        };
        let named = |user, role, groups: &[GroupId]| {
            named_permissions(
                &Subject::seeded(user, role, groups.to_vec()),
                &private(&rules),
            )
        };
        assert!(
            named_permissions(
                &Subject::seeded(user, ServerRole::Admin, vec![]),
                &private(&[]),
            )
            .is_empty()
        );
        assert_eq!(
            named(user, ServerRole::Publisher, &[group]),
            seeded("collaborator")
        );
        assert_eq!(named(user, ServerRole::Viewer, &[group]), seeded("viewer"));
        assert_eq!(
            named(UserId::new(), ServerRole::Publisher, &[group]),
            seeded("viewer")
        );
    }

    #[tokio::test]
    async fn a_space_role_with_deploy_puts_its_holders_among_the_collaborators() {
        use openseat_store::model::RolePerms;
        use openseat_store::repo::RoleRepo;
        use openseat_types::permissions::{Perm, RoleKind};

        let hub = hub().await;
        let owner = with_address(&hub, "owner", ServerRole::Publisher).await;
        let reader = with_address(&hub, "reader", ServerRole::Publisher).await;
        let support = hub.group("support", &[&reader]).await;
        let space = hub.space("sales", &owner, Visibility::Private).await;
        hub.grant(&space, RulePrincipal::Group(support.id), SpaceRole::Viewer)
            .await;
        let roles = hub.auth.role_view();
        let recipients = StoreRecipients::new(Arc::new(hub.store.clone())).with_roles(roles);
        let listed = |role| {
            let recipients = &recipients;
            let space = space.id;
            async move { names(&recipients.resolve_now(space, role).await.unwrap()) }
        };
        assert_eq!(listed(MailRole::Viewers).await, ["reader"]);
        assert!(listed(MailRole::Collaborators).await.is_empty());

        // The role the rule names gains `space.deploy`: its holders are
        // collaborators now, and no longer viewers.
        let mut role = hub
            .store
            .role(RoleKind::Space, "viewer")
            .await
            .unwrap()
            .unwrap();
        let RolePerms::Set(set) = role.permissions else {
            panic!("the viewer role holds a set");
        };
        role.permissions = RolePerms::Set(set.with(Perm::SpaceDeploy));
        let written = hub.store.update_role(&role).await.unwrap();
        hub.auth
            .roles_changed(written.access_revision)
            .await
            .unwrap();
        assert_eq!(listed(MailRole::Collaborators).await, ["reader"]);
        assert!(listed(MailRole::Viewers).await.is_empty());
    }

    #[tokio::test]
    async fn every_group_of_an_account_counts_for_its_reach_not_only_those_a_rule_names() {
        use openseat_store::repo::RoleRepo;
        use openseat_types::permissions::RoleKind;

        let hub = hub().await;
        let owner = with_address(&hub, "owner", ServerRole::Publisher).await;
        let reader = with_address(&hub, "reader", ServerRole::Viewer).await;
        let writers = hub.group("writers", &[&reader]).await;
        let space = hub.space("sales", &owner, Visibility::Private).await;
        hub.grant(
            &space,
            RulePrincipal::Group(writers.id),
            SpaceRole::Collaborator,
        )
        .await;
        let recipients =
            StoreRecipients::new(Arc::new(hub.store.clone())).with_roles(hub.auth.role_view());
        let listed = |role| {
            let recipients = &recipients;
            let space = space.id;
            async move { names(&recipients.resolve_now(space, role).await.unwrap()) }
        };
        // A viewer's reach holds the collaborator rule down to a viewer.
        assert_eq!(listed(MailRole::Viewers).await, ["reader"]);
        assert!(listed(MailRole::Collaborators).await.is_empty());

        // Another group, which no rule names, gives the server role
        // `publisher`, whose reach is every space: a collaborator now.
        let publishers = hub.group("publishers", &[&reader]).await;
        let held = hub
            .store
            .role(RoleKind::Server, "publisher")
            .await
            .unwrap()
            .unwrap();
        let written = hub
            .store
            .set_group_server_role(
                publishers.id,
                publishers.revision,
                Some(("publisher", held.revision)),
                0,
            )
            .await
            .unwrap();
        hub.auth
            .roles_changed(written.access_revision)
            .await
            .unwrap();
        assert_eq!(listed(MailRole::Collaborators).await, ["reader"]);
        assert!(listed(MailRole::Viewers).await.is_empty());
    }

    #[tokio::test]
    async fn roles_that_cannot_be_used_are_an_error_to_try_again_not_an_empty_list() {
        use crate::permissions::{RoleView, RoleWatch};
        let hub = hub().await;
        let owner = with_address(&hub, "owner", ServerRole::Publisher).await;
        let space = hub.space("sales", &owner, Visibility::Private).await;
        // A watch that was never loaded has nothing that may be used.
        let view = RoleView::new(Arc::new(RoleWatch::new(60_000, false)), hub.clock.clone());
        let recipients = StoreRecipients::new(Arc::new(hub.store.clone())).with_roles(view);
        let err = recipients
            .resolve_now(space.id, MailRole::Collaborators)
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            openseat_types::ErrorCode::StorageDatabaseUnavailable
        );
    }
}
