//! What a galaxy role gives (section 3 of the galaxies design): in the
//! galaxy and in its spaces, through every part that reads an account, and
//! in what one account may do to another.

use crate::access::{
    self, SpaceAccess, Subject, Who, galaxy_permissions, galaxy_space_power, limited, my_role,
    named_permissions, space_permissions, visible_spaces,
};
use crate::admin::UserChange;
use crate::cache::AccessCache;
use crate::dashboard_tests::token_for;
use crate::follow::StoreFollowGuard;
use crate::permissions::tests::{row, seeded_rows};
use crate::permissions::{
    Act, Holdings, RoleSnapshot, held_galaxies, target_beyond, target_within,
};
use crate::provider::ExternalIdentity;
use crate::recipients::StoreRecipients;
use crate::roles::NewRole;
use crate::session::Authorized;
use crate::testing::{
    Flaky, Hub, addr, config, config_with_provider, hub, hub_with, hub_with_provider_groups,
};
use crate::token::{IssuedToken, NewToken};
use crate::{AuthConfig, Principal};
use openseat_store::model::{
    AccessRule, GalaxyMember, IdentityId, Owner, Principal as RulePrincipal, RoleRow, ServerRole,
    Space, SpaceRole, User,
};
use openseat_store::repo::{GalaxyRepo, GroupRepo, RoleRepo, SpaceRepo, UserRepo};
use openseat_store::testing_galaxies;
use openseat_types::api::tokens::ScopeEntry;
use openseat_types::id::{GalaxyId, GalaxyMemberId, GroupId, SpaceId, UserId};
use openseat_types::mail::MailRole;
use openseat_types::permissions::{Kind, Perm, PermSet, RoleKind};
use openseat_types::ports::{AccessDecision, Credential, Recipients, Viewer, Visitor};
use openseat_types::project::Visibility;
use openseat_types::{Error, ErrorCode};
use std::sync::Arc;
use std::time::Duration;

/// Keys of roles made for these tests.
const GALAXY_MANAGER: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5b01";
const MIDDLE: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5b02";
const DOOR: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5b03";
const WRITER: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5b05";
const LOST: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5b04";
const LATE: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5b06";

fn galaxy_row(key: &str, name: &str, perms: &[Perm], space_role: Option<&str>) -> RoleRow {
    RoleRow {
        space_role: space_role.map(str::to_owned),
        ..row(RoleKind::Galaxy, key, name, PermSet::of(perms), None, None)
    }
}

/// The seeded roles, a server role that manages galaxies, one whose reach is
/// `collaborator`, a galaxy role that manages members and gives nothing in a
/// space, one that only writes in the spaces, and one whose space role is in
/// no row.
fn roles() -> Arc<RoleSnapshot> {
    let mut rows = seeded_rows();
    let manage = PermSet::of(&[Perm::ServerGalaxiesManage]);
    let server = |key, name, perms, reach| row(RoleKind::Server, key, name, perms, reach, None);
    rows.push(server(
        GALAXY_MANAGER,
        "galaxy-manager",
        manage,
        Some("viewer"),
    ));
    rows.push(server(
        MIDDLE,
        "middle",
        PermSet::EMPTY,
        Some("collaborator"),
    ));
    let door = [Perm::GalaxyOpen, Perm::GalaxyMembersManage];
    rows.push(galaxy_row(DOOR, "door", &door, None));
    rows.push(galaxy_row(
        WRITER,
        "writer",
        &door[..1],
        Some("collaborator"),
    ));
    rows.push(galaxy_row(LOST, "lost", &door, Some("gone")));
    Arc::new(RoleSnapshot::from_rows(&rows, &[], 1, false))
}

/// An account with this server role that holds these galaxy roles.
fn account(server: &str, held: &[(GalaxyId, &str)]) -> Subject {
    let held = held
        .iter()
        .map(|(g, key)| (*g, (*key).to_owned()))
        .collect();
    Subject::new(
        UserId::new(),
        ServerRole::parse(server).unwrap(),
        Vec::new(),
        held_galaxies(held),
        roles(),
    )
}

fn space_set(key: &str) -> PermSet {
    roles().space(key).unwrap().perms
}

fn all_of_a_galaxy() -> PermSet {
    PermSet::kind(Kind::Galaxy)
}

/// A private space of the galaxy with these rules.
fn private(galaxy: GalaxyId, rules: &[AccessRule]) -> SpaceAccess<'_> {
    SpaceAccess {
        owner: Owner::Galaxy(galaxy),
        visibility: Visibility::Private,
        rules,
    }
}

fn rule(principal: RulePrincipal, role: SpaceRole, galaxy_bound: bool) -> AccessRule {
    AccessRule {
        created_at: 0,
        space_id: SpaceId::new(),
        principal,
        role,
        galaxy_bound,
    }
}

#[test]
fn what_each_galaxy_role_gives() {
    use Perm::{GalaxyDelete, GalaxyEventsRead, GalaxyOpen, GalaxySpacesCreate};
    let (analytics, finance) = (GalaxyId::new(), GalaxyId::new());
    let none = PermSet::EMPTY;
    let (owner, viewer) = (space_set("owner"), space_set("viewer"));
    let table = [
        ("gown", "publisher", Some("owner"), all_of_a_galaxy(), owner),
        (
            "gadm",
            "publisher",
            Some("admin"),
            all_of_a_galaxy().without(GalaxyDelete),
            owner,
        ),
        (
            "gpub",
            "publisher",
            Some("publisher"),
            PermSet::of(&[GalaxyOpen, GalaxySpacesCreate]),
            viewer,
        ),
        (
            "gmem",
            "publisher",
            Some("member"),
            PermSet::of(&[GalaxyOpen]),
            viewer,
        ),
        ("pub-plain", "publisher", None, none, none),
        // GX-14: what a role changes counts only within the reach.
        (
            "vwr as admin",
            "viewer",
            Some("admin"),
            PermSet::of(&[GalaxyOpen, GalaxyEventsRead]),
            viewer,
        ),
        // The space role of `publisher` is within the reach of a viewer; the
        // role a creator gets in a new space is not.
        (
            "vwr as publisher",
            "viewer",
            Some("publisher"),
            PermSet::of(&[GalaxyOpen]),
            viewer,
        ),
        (
            "vwr as door",
            "viewer",
            Some(DOOR),
            PermSet::of(&[GalaxyOpen, Perm::GalaxyMembersManage]),
            none,
        ),
        // A key in no row, and a role whose space role is in no row, give
        // nothing.
        ("a gone role", "publisher", Some("gone"), none, none),
        ("a lost space role", "publisher", Some(LOST), none, none),
        ("adm", "admin", None, all_of_a_galaxy(), owner),
        (
            "manager of galaxies",
            GALAXY_MANAGER,
            None,
            PermSet::of(&[GalaxyOpen]),
            none,
        ),
    ];
    for (name, server, held, in_galaxy, in_space) in table {
        let held: Vec<_> = held.map(|key| (analytics, key)).into_iter().collect();
        let subject = account(server, &held);
        assert_eq!(galaxy_permissions(&subject, analytics), in_galaxy, "{name}");
        let ingest = private(analytics, &[]);
        assert_eq!(space_permissions(&subject, &ingest), in_space, "{name}");
        assert_eq!(galaxy_space_power(&subject, analytics), in_space, "{name}");
        // A role in one galaxy is nothing in another.
        let everywhere = account(server, &[]);
        assert_eq!(
            galaxy_permissions(&subject, finance),
            galaxy_permissions(&everywhere, finance),
            "{name}"
        );
        assert_eq!(
            space_permissions(&subject, &private(finance, &[])),
            space_permissions(&everywhere, &private(finance, &[])),
            "{name}"
        );
    }
    // The manager of galaxies opens both, and an administrator holds all.
    for (server, held) in [
        (GALAXY_MANAGER, PermSet::of(&[GalaxyOpen])),
        ("admin", all_of_a_galaxy()),
    ] {
        assert_eq!(galaxy_permissions(&account(server, &[]), finance), held);
    }
    // Two roles in a galaxy, one's own and a group's, are a union.
    let both = account("publisher", &[(analytics, "member"), (analytics, "admin")]);
    let admin = account("publisher", &[(analytics, "admin")]);
    assert_eq!(
        galaxy_permissions(&both, analytics),
        galaxy_permissions(&admin, analytics)
    );
    // A server role this release does not know has no reach: what a galaxy
    // role reads still counts, and nothing in a space.
    let unknown = Subject {
        role: ServerRole::Unknown,
        ..account("viewer", &[(analytics, "admin")])
    };
    assert_eq!(
        galaxy_permissions(&unknown, analytics),
        PermSet::of(&[GalaxyOpen, GalaxyEventsRead])
    );
    assert!(space_permissions(&unknown, &private(analytics, &[])).is_empty());
}

#[test]
fn a_role_with_a_reach_between_viewer_and_owner() {
    let analytics = GalaxyId::new();
    let publisher = account(MIDDLE, &[(analytics, "publisher")]);
    assert_eq!(
        galaxy_permissions(&publisher, analytics),
        PermSet::of(&[Perm::GalaxyOpen, Perm::GalaxySpacesCreate])
    );
    let admin = account(MIDDLE, &[(analytics, "admin")]);
    assert_eq!(
        galaxy_permissions(&admin, analytics),
        PermSet::of(&[Perm::GalaxyOpen, Perm::GalaxyEventsRead])
    );
    // The space role of `admin` is cut to the reach.
    assert_eq!(
        space_permissions(&admin, &private(analytics, &[])),
        space_set("collaborator")
    );
    assert_eq!(
        galaxy_space_power(&admin, analytics),
        space_set("collaborator")
    );
}

#[test]
fn a_bound_rule_counts_only_for_a_member() {
    let (analytics, finance) = (GalaxyId::new(), GalaxyId::new());
    let team = GroupId::new();
    let door = |galaxy| vec![(galaxy, DOOR)];
    // `door` gives nothing in a space, so what is held there is the rule's.
    let cases = [
        ("a member", door(analytics), true),
        ("removed", vec![], false),
        ("a member of finance", door(finance), false),
        (
            "a member by a role in no row",
            vec![(analytics, "gone")],
            false,
        ),
    ];
    for by_group in [false, true] {
        for (name, held, counts) in &cases {
            let mut subject = account("publisher", held);
            subject.groups = vec![team];
            let principal = if by_group {
                RulePrincipal::Group(team)
            } else {
                RulePrincipal::User(subject.user_id)
            };
            let rules = [rule(principal, SpaceRole::Collaborator, true)];
            let ingest = private(analytics, &rules);
            let (want, role) = if *counts {
                (space_set("collaborator"), Some(SpaceRole::Collaborator))
            } else {
                (PermSet::EMPTY, None)
            };
            let case = format!("{name}, by a group: {by_group}");
            assert_eq!(space_permissions(&subject, &ingest), want, "{case}");
            assert_eq!(named_permissions(&subject, &ingest), want, "{case}");
            assert_eq!(my_role(&subject, &ingest), role, "{case}");
            // In a space without a galaxy no bound rule counts.
            for owner in [Owner::User(UserId::new()), Owner::Unknown] {
                let space = SpaceAccess { owner, ..ingest };
                assert!(space_permissions(&subject, &space).is_empty(), "{case}");
            }
        }
    }
}

#[test]
fn grants_are_a_union() {
    let analytics = GalaxyId::new();
    let gadm = account("publisher", &[(analytics, "admin")]);
    let gmem = account("publisher", &[(analytics, "member")]);
    for bound in [false, true] {
        let lower = [rule(
            RulePrincipal::User(gadm.user_id),
            SpaceRole::Viewer,
            bound,
        )];
        // A rule of a lower role takes nothing away.
        let ingest = private(analytics, &lower);
        assert_eq!(space_permissions(&gadm, &ingest), space_set("owner"));
        assert_eq!(my_role(&gadm, &ingest), Some(SpaceRole::Owner));
        // The mail lists follow the rules, not the galaxy role.
        assert_eq!(named_permissions(&gadm, &ingest), space_set("viewer"));
        let higher = [rule(
            RulePrincipal::User(gmem.user_id),
            SpaceRole::Collaborator,
            bound,
        )];
        assert_eq!(
            space_permissions(&gmem, &private(analytics, &higher)),
            space_set("collaborator")
        );
    }
    assert_eq!(
        my_role(&gmem, &private(analytics, &[])),
        Some(SpaceRole::Viewer)
    );
}

#[test]
fn an_empty_galaxy_gives_no_more_power_than_a_full_one() {
    let analytics = GalaxyId::new();
    let door = account("publisher", &[(analytics, DOOR)]);
    assert!(galaxy_permissions(&door, analytics).contains(Perm::GalaxyMembersManage));
    // It gives nothing in the galaxy's spaces, with and without one, so the
    // holder may not give a role that does (B5).
    assert!(galaxy_space_power(&door, analytics).is_empty());
    assert!(space_permissions(&door, &private(analytics, &[])).is_empty());
    // A rule in a space of the galaxy is not the galaxy's.
    let rules = [rule(
        RulePrincipal::User(door.user_id),
        SpaceRole::Owner,
        false,
    )];
    assert_eq!(
        space_permissions(&door, &private(analytics, &rules)),
        space_set("owner")
    );
    assert!(galaxy_space_power(&door, analytics).is_empty());
}

#[test]
fn galaxy_power_from_admin_needs_the_fresh_sign_in() {
    let analytics = GalaxyId::new();
    let adm = limited(&account("admin", &[]));
    assert!(galaxy_permissions(&adm, analytics).is_empty());
    assert!(galaxy_space_power(&adm, analytics).is_empty());
    let member = limited(&account("admin", &[(analytics, "publisher")]));
    assert_eq!(
        galaxy_permissions(&member, analytics),
        PermSet::of(&[Perm::GalaxyOpen, Perm::GalaxySpacesCreate])
    );
    assert_eq!(
        space_permissions(&member, &private(analytics, &[])),
        space_set("viewer")
    );
    // What `server.galaxies.manage` opens waits for the sign-in too.
    let manager = limited(&account(GALAXY_MANAGER, &[]));
    assert!(galaxy_permissions(&manager, analytics).is_empty());
}

/// AC-45: what an account holds in galaxies counts for an act on its
/// identity, as what it holds in spaces does.
#[test]
fn a_target_is_within_the_actor_in_every_galaxy_too() {
    let (analytics, finance) = (GalaxyId::new(), GalaxyId::new());
    let holds = |subject: &Subject| Holdings::of(subject, Default::default());
    let mgr = holds(&account("publisher", &[]));
    let gadm = holds(&account("publisher", &[(analytics, "admin")]));
    let gown = holds(&account("publisher", &[(analytics, "owner")]));
    let gmem = holds(&account("publisher", &[(analytics, "member")]));
    let of_finance = holds(&account("publisher", &[(finance, "owner")]));
    let adm = holds(&account("admin", &[]));
    for (actor, target, within) in [
        (&mgr, &gmem, false),
        (&mgr, &gown, false),
        (&gown, &gadm, true),
        (&gown, &gown, true),
        (&gadm, &gmem, true),
        (&gadm, &gown, false),
        (&gown, &of_finance, false),
        (&adm, &gown, true),
    ] {
        assert_eq!(target_within(actor, target, Act::Identity), within);
        assert_eq!(
            target_beyond(actor, target, Act::Identity).0.is_empty(),
            within
        );
        // Another act counts the server side alone.
        assert!(target_within(actor, target, Act::Other));
        assert!(target_beyond(actor, target, Act::Other).0.is_empty());
    }
    assert_eq!(
        target_beyond(&gadm, &gown, Act::Identity).0,
        PermSet::of(&[Perm::GalaxyDelete])
    );
    // The space role of a galaxy counts before the galaxy has a space.
    let manager = holds(&account(GALAXY_MANAGER, &[]));
    let reader = holds(&account("viewer", &[(analytics, "member")]));
    assert!(!target_within(&manager, &reader, Act::Identity));
    assert_eq!(
        target_beyond(&manager, &reader, Act::Identity).0,
        space_set("viewer")
    );
}

// ------------------------------------------------------- over a store ----

/// The people of the plan, `team`, and two galaxies: `ingest` is a private
/// space of `analytics`, and `finance` has none.
pub(crate) struct World {
    pub(crate) hub: Hub,
    pub(crate) analytics: GalaxyId,
    pub(crate) finance: GalaxyId,
    pub(crate) ingest: Space,
    pub(crate) adm: User,
    /// Manages accounts and groups.
    pub(crate) mgr: User,
    pub(crate) gown: User,
    pub(crate) gadm: User,
    pub(crate) gmem: User,
    pub(crate) plain: User,
}

pub(crate) fn invalid_answer(code: ErrorCode) -> impl Fn(Error) -> Error {
    move |error| {
        assert_eq!(error.code, code, "{error}");
        error
    }
}

impl World {
    /// Gives the principal this role in the galaxy, or ends its membership,
    /// with the revisions as they are stored now.
    pub(crate) async fn member(
        &self,
        galaxy: GalaxyId,
        principal: RulePrincipal,
        role: Option<&str>,
    ) {
        let store = &self.hub.store;
        let members = store.galaxy_members(galaxy).await.unwrap();
        let before = members.iter().find(|m| m.principal == principal);
        let expected = before.map_or(0, |m| m.revision);
        let now = self.hub.now();
        let Some(role) = role else {
            if before.is_some() {
                let ended = store
                    .delete_galaxy_member(galaxy, principal, expected, now)
                    .await;
                assert!(ended.unwrap());
            }
            return;
        };
        let stored = store.role(RoleKind::Galaxy, role).await.unwrap().unwrap();
        let member = GalaxyMember {
            id: GalaxyMemberId::new(),
            created_at: now,
            updated_at: now,
            revision: 1,
            galaxy_id: galaxy,
            principal,
            role: role.to_owned(),
            direct_owner: role == "owner" && matches!(principal, RulePrincipal::User(_)),
        };
        store
            .put_galaxy_member(&member, expected, stored.revision)
            .await
            .unwrap();
    }

    /// Makes a galaxy role in the store as another node does: this one has
    /// not read the roles since.
    pub(crate) async fn role_of_another_node(&self) -> &'static str {
        let row = galaxy_row(LATE, "late", &[Perm::GalaxyOpen], None);
        self.hub.store.insert_role(&row).await.unwrap();
        LATE
    }

    pub(crate) async fn row(&self, user: &User) -> User {
        self.hub.store.user(user.id).await.unwrap().unwrap()
    }

    /// The members of the group, in order.
    pub(crate) async fn members(&self, group: GroupId) -> Vec<UserId> {
        let members = self.hub.store.list_group_members(group).await.unwrap();
        let mut ids: Vec<_> = members.into_iter().map(|m| m.id).collect();
        ids.sort();
        ids
    }

    /// A token of the account with this one scope.
    pub(crate) async fn token(&self, owner: &Principal, scope: &str) -> IssuedToken {
        let new = NewToken {
            label: "t".to_owned(),
            scopes: vec![ScopeEntry::parse_stored(scope).unwrap()],
            expires_at: None,
            user: None,
        };
        let owner = Principal {
            session: None,
            ..owner.clone()
        };
        self.hub.auth.create_token(&owner, new).await.unwrap()
    }

    pub(crate) async fn holds(&self, user: &User, galaxy: GalaxyId) -> PermSet {
        galaxy_permissions(&self.hub.principal(user).await.subject(), galaxy)
    }
}

pub(crate) async fn world() -> World {
    world_on(hub().await).await
}

pub(crate) async fn world_on(hub: Hub) -> World {
    let adm = hub.user("adm", ServerRole::Admin).await;
    let new = NewRole {
        kind: RoleKind::Server,
        name: "account-manager".to_owned(),
        description: String::new(),
        permissions: [
            "server.users.read",
            "server.users.manage",
            "server.groups.read",
            "server.groups.manage",
            // As its targets have, so that only a galaxy tells them apart.
            "server.spaces.create",
        ]
        .map(str::to_owned)
        .to_vec(),
        reach: Some("*".to_owned()),
        every_space: None,
    };
    let actor = hub.principal(&adm).await;
    let made = hub.auth.create_role(&actor, new).await.unwrap();
    let mgr = hub.user("mgr", ServerRole::parse(&made.key).unwrap()).await;
    let (analytics, finance) = (GalaxyId::new(), GalaxyId::new());
    for (id, name) in [(analytics, "analytics"), (finance, "finance")] {
        testing_galaxies::insert_galaxy(&hub.store, id, name)
            .await
            .unwrap();
    }
    let ingest = hub.space("ingest", &adm, Visibility::Private).await;
    testing_galaxies::give_to_galaxy(&hub.store, ingest.id, analytics)
        .await
        .unwrap();
    let ingest = hub.store.space(ingest.id).await.unwrap().unwrap();
    let world = World {
        gown: hub.user("gown", ServerRole::Publisher).await,
        gadm: hub.user("gadm", ServerRole::Publisher).await,
        gmem: hub.user("gmem", ServerRole::Publisher).await,
        plain: hub.user("pub-plain", ServerRole::Publisher).await,
        hub,
        analytics,
        finance,
        ingest,
        adm,
        mgr,
    };
    for (user, role) in [
        (&world.gown, "owner"),
        (&world.gadm, "admin"),
        (&world.gmem, "member"),
    ] {
        world
            .member(analytics, RulePrincipal::User(user.id), Some(role))
            .await;
    }
    world
}

/// The two readers of the store: an account's own roles and its groups', and
/// a group's.
#[tokio::test]
async fn the_store_reads_the_galaxy_roles_of_an_account_and_of_a_group() {
    let w = world().await;
    let store = &w.hub.store;
    let team = w.hub.group("team", &[&w.gmem, &w.plain]).await;
    let others = w.hub.group("others", &[&w.gown]).await;
    for (galaxy, role) in [(w.analytics, "publisher"), (w.finance, "admin")] {
        w.member(galaxy, RulePrincipal::Group(team.id), Some(role))
            .await;
    }
    let sorted = |mut roles: Vec<(GalaxyId, String)>| {
        roles.sort();
        roles
    };
    let role = |galaxy, key: &str| (galaxy, key.to_owned());
    for (user, want) in [
        (
            &w.gmem,
            vec![
                role(w.analytics, "member"),
                role(w.analytics, "publisher"),
                role(w.finance, "admin"),
            ],
        ),
        (
            &w.plain,
            vec![role(w.analytics, "publisher"), role(w.finance, "admin")],
        ),
        (&w.gown, vec![role(w.analytics, "owner")]),
        (&w.adm, vec![]),
    ] {
        let read = store.galaxy_roles_of_user(user.id).await.unwrap();
        assert_eq!(sorted(read), sorted(want), "{}", user.name);
    }
    assert_eq!(
        sorted(store.galaxy_roles_of_group(team.id).await.unwrap()),
        sorted(vec![
            role(w.analytics, "publisher"),
            role(w.finance, "admin")
        ])
    );
    assert!(
        store
            .galaxy_roles_of_group(others.id)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Every part that reads an account from the store reads its galaxy roles.
#[tokio::test]
async fn a_galaxy_role_counts_wherever_an_account_is_read() {
    let w = world().await;
    let auth = &w.hub.auth;
    let mut gadm = w.row(&w.gadm).await;
    gadm.email = Some("gadm@example.org".to_owned());
    gadm.email_verified = true;
    let gadm = w.hub.store.update_user(&gadm).await.unwrap();
    let store = Arc::new(w.hub.store.clone());
    let recipients = StoreRecipients::new(Arc::clone(&store));
    let guard = StoreFollowGuard::new(store, 1_000);
    for (user, member) in [(&gadm, true), (&w.plain, false)] {
        let name = &user.name;
        // A sign-in session, with the list of spaces.
        let session = w.hub.principal(user).await;
        let subject = session.subject();
        let listed = visible_spaces(Who::User(&subject), [(&w.ingest, [].as_slice())]);
        assert_eq!(listed.len(), usize::from(member), "{name}");
        // A token, read through the cache.
        let made = w.token(&session, "read").await;
        let bearer = auth.authenticate_bearer(&made.value, None).await.unwrap();
        assert_eq!(bearer.galaxies, session.galaxies, "{name}");
        assert_eq!(
            bearer.holds_in_galaxy(w.analytics, Perm::GalaxyOpen, w.hub.now()),
            member,
            "{name}"
        );
        // The proxy, for an instance of one user and on the way in.
        let opens = auth.cache().user_may_open(user.id, w.ingest.id).await;
        assert_eq!(opens, Some(member), "{name}");
        let start = auth.begin_content_session(
            w.hub.at(&w.ingest).await,
            &openseat_types::ports::ReturnPath::new("/").unwrap(),
        );
        let signed_in = w.hub.sign_in(name).await;
        let outcome = auth
            .authorize(Some(&signed_in.value), w.ingest.id, &start.state)
            .await
            .unwrap();
        assert_eq!(!matches!(outcome, Authorized::Denied), member, "{name}");
        // Work done for the account.
        let (_, held) = auth
            .user_permissions_now(user.id, Some(w.ingest.id))
            .await
            .unwrap()
            .unwrap();
        let want = if member {
            space_set("owner")
        } else {
            PermSet::EMPTY
        };
        assert_eq!(held, Some(want), "{name}");
        let opened = auth.spaces_opened_now(user.id, &[w.ingest.id]).await;
        assert_eq!(opened.unwrap().unwrap().opened, [Some(member)], "{name}");
        let may = auth
            .may_set_visibility_now(user.id, w.ingest.id, Visibility::Public)
            .await;
        assert_eq!(may.unwrap(), Some(member), "{name}");
        let held = auth.holdings(user.id).await.unwrap();
        assert_eq!(held.spaces.contains_key(&w.ingest.id), member, "{name}");
        assert_eq!(held.galaxies.contains_key(&w.analytics), member, "{name}");
        // Following, and the mail to who set it up.
        let source = openseat_types::ports::FollowedSource {
            space: w.ingest.id,
            owner: user.id,
            integration: openseat_types::id::IntegrationId::new(),
            repository: "acme/reports".into(),
            git_ref: "main".into(),
            path: ".".into(),
        };
        use openseat_types::api::sources::FollowStop;
        use openseat_types::ports::FollowGuard;
        let stop = guard.owner_can_deploy(&source, 0).await.unwrap();
        let want = if member {
            FollowStop::ConnectionMissing
        } else {
            FollowStop::OwnerLostAccess
        };
        assert_eq!(stop, Some(want), "{name}");
        let mailed = recipients.source_owner(w.ingest.id, user.id).await.unwrap();
        assert_eq!(mailed.is_some(), member, "{name}");
    }
}

/// The rule of a creator puts them on the mail list while they are a member,
/// and not after they left.
#[tokio::test]
async fn a_bound_rule_names_a_member_for_mail() {
    let w = world().await;
    let mut row = w.row(&w.gmem).await;
    row.email = Some("gmem@example.org".to_owned());
    row.email_verified = true;
    w.hub.store.update_user(&row).await.unwrap();
    let creator = RulePrincipal::User(w.gmem.id);
    // A rule of the test, bound to the galaxy as a newer write makes it.
    testing_galaxies::write_owners(&w.hub.store, w.ingest.id, Some(w.adm.id), None)
        .await
        .unwrap();
    w.hub
        .grant(&w.ingest, creator, SpaceRole::Collaborator)
        .await;
    testing_galaxies::give_to_galaxy(&w.hub.store, w.ingest.id, w.analytics)
        .await
        .unwrap();
    testing_galaxies::bind_rule(&w.hub.store, w.ingest.id, creator)
        .await
        .unwrap();
    let recipients = StoreRecipients::new(Arc::new(w.hub.store.clone()));
    let mailed = async || {
        let list = recipients.resolve(w.ingest.id, MailRole::Collaborators);
        list.await.unwrap().len()
    };
    assert_eq!(mailed().await, 1);
    w.member(w.analytics, creator, None).await;
    assert_eq!(mailed().await, 0);
}

#[tokio::test]
async fn a_member_who_is_removed_loses_the_proxy_within_the_ttl() {
    let w = world().await;
    let team = w.hub.group("team", &[&w.plain]).await;
    w.member(w.analytics, RulePrincipal::Group(team.id), Some("member"))
        .await;
    let cache = |seconds| {
        AccessCache::new(
            Flaky::new(&w.hub.store),
            w.hub.clock.clone(),
            Duration::from_secs(seconds),
            Duration::from_secs(300),
            100,
        )
    };
    let at = w.hub.at(&w.ingest).await;
    let (here, elsewhere) = (cache(30), cache(30));
    let viewer = |user: &User| Viewer {
        user_id: user.id,
        name: user.name.clone(),
        groups: Vec::new(),
        credential: Credential::ContentSession {
            id: openseat_types::id::ContentSessionId::new(),
            scope: openseat_types::ports::SessionScope::Address(at),
        },
        ends_at: None,
    };
    let (direct, by_team) = (viewer(&w.gmem), viewer(&w.plain));
    let asked = async |cache: &AccessCache<Flaky>| {
        (
            cache.may_open(Visitor::Viewer(&direct), at).await,
            cache.may_open(Visitor::Viewer(&by_team), at).await,
        )
    };
    let (allow, deny) = (AccessDecision::Allow, AccessDecision::Deny);
    let both = (allow, allow);
    assert_eq!(asked(&here).await, both);
    assert_eq!(asked(&elsewhere).await, both);

    w.member(w.analytics, RulePrincipal::User(w.gmem.id), None)
        .await;
    w.member(w.analytics, RulePrincipal::Group(team.id), None)
        .await;
    // Here the write says so, by account and for a group.
    here.invalidate_user(w.gmem.id);
    assert_eq!(asked(&here).await, (deny, allow));
    here.invalidate_groups();
    assert_eq!(asked(&here).await, (deny, deny));
    // Elsewhere the entry lasts for the TTL and not longer.
    w.hub.clock.advance(29_000);
    assert_eq!(asked(&elsewhere).await, both);
    w.hub.clock.advance(1_000);
    assert_eq!(asked(&elsewhere).await, (deny, deny));
}

/// GX-55: a token uses in a galaxy what its scope covers there.
#[tokio::test]
async fn a_credential_uses_in_a_galaxy_what_its_scope_covers() {
    let w = world().await;
    let gown = w.hub.principal(&w.gown).await;
    let with = |scopes: &[&str]| Principal {
        scopes: Some(
            scopes
                .iter()
                .map(|s| ScopeEntry::parse_stored(s).unwrap())
                .collect(),
        ),
        ..gown.clone()
    };
    let used = |p: &Principal, galaxy| {
        Perm::ALL
            .into_iter()
            .filter(|perm| p.holds_in_galaxy(galaxy, *perm, w.hub.now()))
            .fold(PermSet::EMPTY, PermSet::with)
    };
    let reads = PermSet::of(&[Perm::GalaxyOpen, Perm::GalaxyEventsRead]);
    for (credential, want) in [
        (gown.clone(), all_of_a_galaxy()),
        (with(&["admin"]), all_of_a_galaxy()),
        (with(&["deploy"]), all_of_a_galaxy()),
        (with(&["read"]), reads),
        (with(&["deploy:ingest"]), PermSet::EMPTY),
        (with(&["run"]), PermSet::EMPTY),
        (with(&["space-role:owner"]), PermSet::EMPTY),
    ] {
        assert_eq!(used(&credential, w.analytics), want);
        assert!(used(&credential, w.finance).is_empty());
    }
}

/// AC-45: who manages accounts does not sign in as a member of a galaxy who
/// holds there what the manager does not, by an own role or by a group's,
/// also in a galaxy that has no space yet.
#[tokio::test]
async fn an_account_manager_does_not_take_over_a_member_of_a_galaxy() {
    let w = world().await;
    let auth = &w.hub.auth;
    let mgr = w.hub.principal(&w.mgr).await;
    let by_team = w.hub.user("of-team", ServerRole::Publisher).await;
    let of_finance = w.hub.user("of-finance", ServerRole::Viewer).await;
    let team = w.hub.group("team", &[&by_team]).await;
    w.member(w.analytics, RulePrincipal::Group(team.id), Some("member"))
        .await;
    w.member(
        w.finance,
        RulePrincipal::User(of_finance.id),
        Some("member"),
    )
    .await;
    let refused = invalid_answer(ErrorCode::RoleTargetExceeds);
    for (user, named) in [
        (&w.gown, "galaxy.delete"),
        (&w.gmem, "galaxy.open"),
        (&by_team, "galaxy.open"),
        (&of_finance, "galaxy.open"),
    ] {
        let row = w.row(user).await;
        let answer = auth.reset_password(&mgr, row.id, row.revision).await;
        let error = refused(answer.map(|_| ()).unwrap_err());
        assert!(error.message.contains(named), "{error}");
        assert!(
            error.message.contains("in every space or galaxy where"),
            "{error}"
        );
        // The galaxy is not named: the manager may not see it.
        assert!(!error.message.contains("analytics"), "{error}");
        let linked = auth
            .link_identity(&mgr, row.id, "company", "s-1", false)
            .await;
        refused(linked.map(|_| ()).unwrap_err());
        assert_eq!(w.row(user).await.password_hash, row.password_hash);
        // Disabling lets nobody in: it counts the server side alone.
        let off = UserChange {
            disabled: Some(true),
            ..UserChange::default()
        };
        auth.update_user(&mgr, row.id, row.revision, off)
            .await
            .unwrap();
    }
    // An account in no galaxy, and an administrator's act on a member.
    let row = w.row(&w.plain).await;
    auth.reset_password(&mgr, row.id, row.revision)
        .await
        .unwrap();
    let adm = w.hub.principal(&w.adm).await;
    let row = w.row(&w.gadm).await;
    auth.reset_password(&adm, row.id, row.revision)
        .await
        .unwrap();
}

/// A manager who holds as much in the galaxy may act on its members; a token
/// that covers no galaxy may not.
#[tokio::test]
async fn a_manager_who_holds_as_much_in_the_galaxy_acts_on_its_members() {
    let w = world().await;
    let auth = &w.hub.auth;
    w.member(w.analytics, RulePrincipal::User(w.mgr.id), Some("admin"))
        .await;
    let mgr = w.hub.principal(&w.mgr).await;
    let narrow = Principal {
        scopes: Some(vec![
            ScopeEntry::parse_stored("server.users.manage").unwrap(),
            ScopeEntry::parse_stored("space-role:owner").unwrap(),
            ScopeEntry::parse_stored("server.spaces.create").unwrap(),
        ]),
        ..mgr.clone()
    };
    let refused = invalid_answer(ErrorCode::RoleTargetExceeds);
    let row = w.row(&w.gmem).await;
    let answer = auth.reset_password(&narrow, row.id, row.revision).await;
    let error = refused(answer.map(|_| ()).unwrap_err());
    assert!(error.message.contains("here: galaxy.open."), "{error}");
    auth.reset_password(&mgr, row.id, row.revision)
        .await
        .unwrap();
    // `owner` holds more than `admin`.
    let row = w.row(&w.gown).await;
    let answer = auth.reset_password(&mgr, row.id, row.revision).await;
    let error = refused(answer.map(|_| ()).unwrap_err());
    assert!(error.message.contains("here: galaxy.delete."), "{error}");
}

/// DL-10: a group that is a member of a galaxy is changed only by who may
/// give its role there.
#[tokio::test]
async fn a_member_group_is_a_way_into_the_galaxy() {
    let w = world().await;
    let auth = &w.hub.auth;
    let team = w.hub.group("team", &[&w.gmem]).await;
    let refused = invalid_answer(ErrorCode::RoleNotHeld);
    let mgr = w.hub.principal(&w.mgr).await;
    // In a galaxy with a space, and in one without.
    for galaxy in [w.analytics, w.finance] {
        w.member(galaxy, RulePrincipal::Group(team.id), Some("admin"))
            .await;
        // Adding, removing, adding with a new name, and deleting.
        for (name, members) in [
            ("team", vec![w.gmem.id, w.plain.id]),
            ("team", vec![]),
            ("crew", vec![w.gmem.id, w.plain.id]),
        ] {
            let row = w.hub.store.group(team.id).await.unwrap().unwrap();
            let answer = auth
                .update_group(&mgr, row.id, row.revision, name, &members)
                .await;
            let error = refused(answer.map(|_| ()).unwrap_err());
            assert!(error.message.contains("galaxy.members.manage"), "{error}");
            assert!(!error.message.contains("analytics"), "{error}");
        }
        let row = w.hub.store.group(team.id).await.unwrap().unwrap();
        let deleted = auth.delete_group(&mgr, row.id, row.revision).await;
        refused(deleted.unwrap_err());
        assert_eq!(row.name, "team");
        assert_eq!(w.members(team.id).await, [w.gmem.id]);
        // A change of the name alone gives nobody anything.
        let renamed = auth
            .update_group(&mgr, row.id, row.revision, "crew", &[w.gmem.id])
            .await
            .unwrap();
        auth.update_group(&mgr, row.id, renamed.revision, "team", &[w.gmem.id])
            .await
            .unwrap();
        w.member(galaxy, RulePrincipal::Group(team.id), None).await;
    }
    let details = w.hub.events.details("role.denied");
    assert_eq!(details[0]["act"], "group.members");
    assert_eq!(details[0]["target"], "team");

    // An administrator may, and the account is then a galaxy admin.
    w.member(w.analytics, RulePrincipal::Group(team.id), Some("admin"))
        .await;
    assert!(w.holds(&w.plain, w.analytics).await.is_empty());
    let adm = w.hub.principal(&w.adm).await;
    let row = w.hub.store.group(team.id).await.unwrap().unwrap();
    auth.update_group(&adm, row.id, row.revision, "team", &[w.gmem.id, w.plain.id])
        .await
        .unwrap();
    assert_eq!(
        w.holds(&w.plain, w.analytics).await,
        all_of_a_galaxy().without(Perm::GalaxyDelete)
    );
}

/// Who holds a galaxy's role there gives it by a group of the galaxy, within
/// the scope of the credential, and no role above it and none elsewhere.
#[tokio::test]
async fn a_member_group_is_changed_by_who_holds_its_role() {
    let w = world().await;
    let auth = &w.hub.auth;
    let team = w.hub.group("team", &[]).await;
    w.member(w.analytics, RulePrincipal::User(w.mgr.id), Some("admin"))
        .await;
    let mgr = w.hub.principal(&w.mgr).await;
    let with = |scopes: &[&str]| Principal {
        scopes: Some(
            scopes
                .iter()
                .map(|s| ScopeEntry::parse_stored(s).unwrap())
                .collect(),
        ),
        ..mgr.clone()
    };
    let add = async |actor: &Principal, members: &[UserId]| {
        let row = w.hub.store.group(team.id).await.unwrap().unwrap();
        auth.update_group(actor, row.id, row.revision, "team", members)
            .await
            .map(|_| ())
            .map_err(|e| e.code)
    };
    let not_held = Err(ErrorCode::RoleNotHeld);
    let group = RulePrincipal::Group(team.id);
    let one = [w.plain.id];
    let manage = "server.groups.manage";

    w.member(w.analytics, group, Some("admin")).await;
    // Every space permission, and no permission of galaxies.
    let all_spaces = with(&[manage, "space-role:owner"]);
    assert_eq!(add(&all_spaces, &one).await, not_held);
    // The word `deploy` covers both; for one space it covers no galaxy.
    let one_space = with(&[manage, "deploy:ingest"]);
    assert_eq!(add(&one_space, &one).await, not_held);
    assert_eq!(add(&with(&[manage, "deploy"]), &one).await, Ok(()));
    assert_eq!(add(&mgr, &[]).await, Ok(()));
    assert_eq!(add(&mgr, &one).await, Ok(()));
    assert_eq!(add(&mgr, &[]).await, Ok(()));

    // `owner` is above `admin`; `finance` is another galaxy; a role in no
    // row is nobody's to give.
    w.member(w.analytics, group, Some("owner")).await;
    assert_eq!(add(&mgr, &one).await, not_held);
    w.member(w.analytics, group, None).await;
    w.member(w.finance, group, Some("member")).await;
    assert_eq!(add(&mgr, &one).await, not_held);
    let late = w.role_of_another_node().await;
    w.member(w.finance, group, Some(late)).await;
    assert_eq!(add(&mgr, &one).await, Err(ErrorCode::RoleNotFound));
    assert!(w.members(team.id).await.is_empty());
}

/// GX-15 and DL-8: a galaxy role is given by who holds its permissions in
/// that galaxy and gets its space role from the galaxy itself, within the
/// scope of the credential.
#[tokio::test]
async fn what_a_galaxy_role_is_given_by() {
    let w = world().await;
    let gown = w.hub.principal(&w.gown).await;
    let may = |actor: &Principal, galaxy, role: &str| {
        w.hub
            .auth
            .require_give_galaxy(actor, galaxy, role, "test", "target")
            .map_err(|e| e.code)
    };
    let holder = |held: &[(GalaxyId, &str)], scopes: Option<&[&str]>| Principal {
        galaxies: held_galaxies(held.iter().map(|(g, k)| (*g, (*k).to_owned())).collect()),
        roles: roles(),
        scopes: scopes.map(|scopes| {
            let parse = |s: &&str| ScopeEntry::parse_stored(s).unwrap();
            scopes.iter().map(parse).collect()
        }),
        ..gown.clone()
    };
    let not_held = Err(ErrorCode::RoleNotHeld);
    // `finance` has no space, and it is the same there as in `analytics`.
    for galaxy in [w.analytics, w.finance] {
        let admin = holder(&[(galaxy, "admin")], None);
        assert_eq!(may(&admin, galaxy, "admin"), Ok(()));
        assert_eq!(may(&admin, galaxy, "member"), Ok(()));
        assert_eq!(may(&admin, galaxy, DOOR), Ok(()));
        assert_eq!(may(&admin, galaxy, "owner"), not_held);
        assert_eq!(may(&admin, galaxy, "gone"), Err(ErrorCode::RoleNotFound));
        assert_eq!(may(&admin, GalaxyId::new(), "member"), not_held);
        // `door` manages members and gives nothing in a space: its holder
        // makes nobody a member who reads the spaces.
        let door = holder(&[(galaxy, DOOR)], None);
        assert_eq!(may(&door, galaxy, DOOR), Ok(()));
        assert_eq!(may(&door, galaxy, "member"), not_held);
        assert_eq!(may(&door, galaxy, "admin"), not_held);
        // The scope counts for the permissions of the galaxy, and for those
        // of the space role: `read` covers `galaxy.open` and no deployment.
        for (scope, role, want) in [
            ("read", "member", Ok(())),
            ("read", DOOR, not_held),
            ("read", WRITER, not_held),
            ("deploy", WRITER, Ok(())),
            ("deploy", "owner", Ok(())),
            ("deploy:ingest", "member", not_held),
            ("space-role:owner", "member", not_held),
        ] {
            let owner = holder(&[(galaxy, "owner")], Some(&[scope]));
            assert_eq!(may(&owner, galaxy, role), want, "{scope} {role}");
        }
    }
}

/// Two managers of galaxies open the same galaxies. A token of one that
/// covers no galaxy does not reach the other's identity.
#[tokio::test]
async fn a_token_that_covers_no_galaxy_is_below_a_manager_of_galaxies() {
    let w = world().await;
    let adm = w.hub.principal(&w.adm).await;
    let new = NewRole {
        kind: RoleKind::Server,
        name: "keeper".to_owned(),
        description: String::new(),
        permissions: vec![
            "server.users.manage".to_owned(),
            "server.galaxies.manage".to_owned(),
        ],
        reach: None,
        every_space: None,
    };
    let made = w.hub.auth.create_role(&adm, new).await.unwrap();
    let role = ServerRole::parse(&made.key).unwrap();
    let actor = w.hub.user("keeper-1", role).await;
    let actor = w.hub.principal(&actor).await;
    let target = w.hub.user("keeper-2", role).await;
    let entry = format!("server-role:{}", made.key);
    let narrow = Principal {
        scopes: Some(vec![ScopeEntry::parse_stored(&entry).unwrap()]),
        ..actor.clone()
    };
    let row = w.row(&target).await;
    let reset = async |actor| {
        let answer = w.hub.auth.reset_password(actor, row.id, row.revision);
        answer.await.map(|_| ())
    };
    let error = invalid_answer(ErrorCode::RoleTargetExceeds)(reset(&narrow).await.unwrap_err());
    assert!(error.message.contains("here: galaxy.open."), "{error}");
    reset(&actor).await.unwrap();
}

/// The refusal of `admin` names the role as well as the permissions that are
/// missing, as the refusal of an act on an administrator does.
#[tokio::test]
async fn a_refused_admin_is_named_beside_what_is_missing() {
    let w = world().await;
    let mgr = w.hub.principal(&w.mgr).await;
    let answer = w
        .hub
        .auth
        .create_user(&mgr, "new", None, ServerRole::Admin)
        .await;
    let error = invalid_answer(ErrorCode::RoleNotHeld)(answer.map(|_| ()).unwrap_err());
    assert!(
        error
            .message
            .contains("space.settings.read and the role `admin`, which you do not hold here"),
        "{error}"
    );
    let details = w.hub.events.details("role.denied");
    let missing = details.last().unwrap()["missing"].as_str().unwrap();
    let mut listed: Vec<&str> = missing.split(", ").collect();
    assert_eq!(listed.pop(), Some("admin"), "{missing}");
    assert!(listed.contains(&"server.roles.manage"), "{missing}");
}

/// A shown token lists the permissions of galaxies that its words give, and
/// says as held what the account holds in at least one galaxy.
#[tokio::test]
async fn a_shown_word_says_what_the_account_holds_in_a_galaxy() {
    let w = world().await;
    let adm = w.hub.principal(&w.adm).await;
    let galaxy = |names: &[String]| -> Vec<String> {
        let of = |name: &&String| name.starts_with("galaxy.");
        names.iter().filter(of).cloned().collect()
    };
    let reads = ["galaxy.events.read", "galaxy.open"].as_slice();
    for (user, word, held) in [
        (&w.gown, "read", reads),
        (&w.gmem, "read", &["galaxy.open"]),
        (&w.gmem, "deploy", &["galaxy.open"]),
        (&w.gown, "deploy:ingest", &[]),
        (&w.plain, "read", &[]),
        (&w.adm, "read", reads),
    ] {
        let owner = w.hub.principal(user).await;
        let made = w.token(&owner, word).await;
        let shown = w.hub.auth.show_token(&adm, made.token.id).await.unwrap();
        let entry = &shown.gives[0];
        let case = format!("{} {word}", user.name);
        assert_eq!(galaxy(&entry.held), held, "{case}");
        let given = match word {
            "read" => 2,
            "deploy" => 8,
            _ => 0,
        };
        assert_eq!(galaxy(&entry.permissions).len(), given, "{case}");
    }
    // A disabled account holds nothing.
    let mut row = w.row(&w.gown).await;
    row.disabled = true;
    w.hub.store.update_user(&row).await.unwrap();
    let tokens = w.hub.auth.list_tokens(&adm, Some(w.gown.id)).await.unwrap();
    for token in tokens {
        let shown = w.hub.auth.show_token(&adm, token.id).await.unwrap();
        assert!(shown.gives[0].held.is_empty());
    }
}

/// The permission checks of the module are asked of the real store's rules
/// too: a member's holdings have the space and the galaxy.
#[tokio::test]
async fn the_holdings_of_a_member() {
    let w = world().await;
    let held = w.hub.auth.holdings(w.gmem.id).await.unwrap();
    assert_eq!(held.spaces[&w.ingest.id], space_set("viewer"));
    assert_eq!(
        held.galaxies[&w.analytics],
        PermSet::of(&[Perm::GalaxyOpen]) | space_set("viewer")
    );
    assert_eq!(held.galaxies.len(), 1);
    assert!(held.every_galaxy.is_empty());
    let held = w.hub.auth.holdings(w.adm.id).await.unwrap();
    assert!(held.galaxies.is_empty());
    assert_eq!(held.every_galaxy, all_of_a_galaxy());
    assert!(access::holds_admin(
        &w.hub.principal(&w.adm).await.subject()
    ));
}

/// AC-45: the actor who signs in as an account can give it a server role of
/// the actor's own reach, so what the account's reach holds back in a galaxy
/// counts.
#[tokio::test]
async fn what_a_targets_reach_holds_back_in_a_galaxy_counts() {
    let w = world().await;
    let auth = &w.hub.auth;
    // Its role gives it no more than `member` does while it is a `viewer`.
    let held_back = w.hub.user("held-back", ServerRole::Viewer).await;
    let direct = RulePrincipal::User(held_back.id);
    w.member(w.analytics, direct, Some("publisher")).await;
    let open = PermSet::of(&[Perm::GalaxyOpen]);
    assert_eq!(w.holds(&held_back, w.analytics).await, open);
    let mgr_there = RulePrincipal::User(w.mgr.id);
    w.member(w.analytics, mgr_there, Some("member")).await;
    let mgr = w.hub.principal(&w.mgr).await;
    let reset = async |actor: &Principal| {
        let row = w.row(&held_back).await;
        let answer = auth.reset_password(actor, row.id, row.revision).await;
        answer.map(|_| ())
    };
    let refused = invalid_answer(ErrorCode::RoleTargetExceeds);
    let error = refused(reset(&mgr).await.unwrap_err());
    assert!(
        error.message.contains("here: galaxy.spaces.create."),
        "{error}"
    );
    // The space role of the galaxy too, also in a galaxy without a space.
    w.member(w.analytics, direct, None).await;
    w.member(w.finance, direct, Some("owner")).await;
    w.member(w.finance, mgr_there, Some("member")).await;
    let mgr = w.hub.principal(&w.mgr).await;
    let error = refused(reset(&mgr).await.unwrap_err());
    assert!(error.message.contains("space.delete"), "{error}");
    assert!(error.message.contains("galaxy.delete"), "{error}");
    // Another act counts the server side alone.
    auth.require_target_within(&mgr, held_back.id, "held-back", Act::Other, "test")
        .await
        .unwrap();

    // Who holds as much in the galaxy may, and an administrator.
    let adm = w.hub.principal(&w.adm).await;
    reset(&adm).await.unwrap();
    w.member(w.finance, mgr_there, Some("owner")).await;
    let mgr = w.hub.principal(&w.mgr).await;
    reset(&mgr).await.unwrap();
}

/// Who cannot give a wider reach than the account's own does not wake what
/// the account's reach holds back.
#[tokio::test]
async fn what_the_actor_cannot_wake_does_not_count() {
    let w = world().await;
    let adm = w.hub.principal(&w.adm).await;
    let new = NewRole {
        kind: RoleKind::Server,
        name: "narrow-manager".to_owned(),
        description: String::new(),
        permissions: vec!["server.users.manage".to_owned()],
        reach: Some("viewer".to_owned()),
        every_space: None,
    };
    let made = w.hub.auth.create_role(&adm, new).await.unwrap();
    let role = ServerRole::parse(&made.key).unwrap();
    let narrow = w.hub.user("narrow", role).await;
    let target = w.hub.user("held-back", ServerRole::Viewer).await;
    for (user, role) in [(&narrow, "member"), (&target, "publisher")] {
        w.member(w.analytics, RulePrincipal::User(user.id), Some(role))
            .await;
    }
    let narrow = w.hub.principal(&narrow).await;
    let row = w.row(&target).await;
    w.hub
        .auth
        .reset_password(&narrow, row.id, row.revision)
        .await
        .unwrap();
}

/// A galaxy role that the snapshot does not have (one made on another node
/// a moment ago) gives nothing, and nobody can say what it will give: only
/// an administrator acts on the identity of an account that has one.
#[tokio::test]
async fn a_target_with_an_unknown_galaxy_role_is_for_an_administrator() {
    let w = world().await;
    let auth = &w.hub.auth;
    let team = w.hub.group("team", &[&w.plain]).await;
    let by_team = RulePrincipal::Group(team.id);
    let late = w.role_of_another_node().await;
    w.member(w.finance, by_team, Some(late)).await;
    assert!(w.holds(&w.plain, w.finance).await.is_empty());
    let mgr = w.hub.principal(&w.mgr).await;
    let adm = w.hub.principal(&w.adm).await;
    let narrow_adm = Principal {
        scopes: Some(vec![
            ScopeEntry::parse_stored("server-role:admin").unwrap(),
            ScopeEntry::parse_stored("deploy").unwrap(),
        ]),
        ..adm.clone()
    };
    for actor in [&mgr, &narrow_adm] {
        let row = w.row(&w.plain).await;
        let answer = auth.reset_password(actor, row.id, row.revision).await;
        let refused = invalid_answer(ErrorCode::RoleTargetExceeds);
        let error = refused(answer.map(|_| ()).unwrap_err());
        assert!(
            error.message.contains("a role that is not known"),
            "{error}"
        );
        assert!(!error.message.contains("galaxy"), "{error}");
    }
    let details = w.hub.events.details("role.denied");
    assert_eq!(details[0]["missing"], "an unknown role");
    let other = async |actor: &Principal, id, act| {
        auth.require_target_within(actor, id, "name", act, "test")
            .await
            .map_err(|e| e.code)
    };
    assert_eq!(other(&mgr, w.plain.id, Act::Other).await, Ok(()));
    assert_eq!(other(&adm, w.plain.id, Act::Identity).await, Ok(()));
    // One's own account is within itself.
    let own = RulePrincipal::User(w.mgr.id);
    w.member(w.finance, own, Some(late)).await;
    let mgr = w.hub.principal(&w.mgr).await;
    assert_eq!(other(&mgr, w.mgr.id, Act::Identity).await, Ok(()));

    // A role whose space role is in no row is as unknown.
    let analytics = w.analytics;
    for (key, known) in [(DOOR, true), (LOST, false), ("gone", false)] {
        let held = held_galaxies(vec![(analytics, key.to_owned())]);
        assert_eq!(roles().knows_galaxy_roles(&held), known, "{key}");
    }
}

/// An administrator takes the members out of a group whose galaxy role the
/// node does not know, and deletes the group. Nobody else does.
#[tokio::test]
async fn an_administrator_changes_a_group_with_an_unknown_galaxy_role() {
    let w = world().await;
    let auth = &w.hub.auth;
    let team = w.hub.group("team", &[&w.gmem]).await;
    let by_team = RulePrincipal::Group(team.id);
    let late = w.role_of_another_node().await;
    w.member(w.finance, by_team, Some(late)).await;
    let mgr = w.hub.principal(&w.mgr).await;
    let adm = w.hub.principal(&w.adm).await;
    let row = w.hub.store.group(team.id).await.unwrap().unwrap();
    let answer = auth
        .update_group(&mgr, row.id, row.revision, "team", &[])
        .await;
    invalid_answer(ErrorCode::RoleNotFound)(answer.map(|_| ()).unwrap_err());
    let deleted = auth.delete_group(&mgr, row.id, row.revision).await;
    invalid_answer(ErrorCode::RoleNotFound)(deleted.unwrap_err());
    assert_eq!(w.members(team.id).await, [w.gmem.id]);

    auth.update_group(&adm, row.id, row.revision, "team", &[])
        .await
        .unwrap();
    assert!(w.members(team.id).await.is_empty());
    let row = w.hub.store.group(team.id).await.unwrap().unwrap();
    auth.delete_group(&adm, row.id, row.revision).await.unwrap();
}

/// The dashboard's token carries the galaxy roles of its account, for a
/// request and for a followed stream that asks again.
#[tokio::test]
async fn the_dashboard_reads_the_galaxy_roles() {
    let w = world().await;
    let auth = &w.hub.auth;
    for (user, member) in [(&w.gadm, true), (&w.plain, false)] {
        let (_, issued) = token_for(&w.hub, &user.name).await;
        let request = auth.authenticate_bearer(&issued.value, None).await;
        let again = auth
            .authenticate_dashboard_again(&issued.value, None, None)
            .await;
        for p in [request.unwrap(), again.unwrap()] {
            assert!(p.is_dashboard());
            let now = w.hub.now();
            for perm in [Perm::GalaxyOpen, Perm::GalaxyEventsRead] {
                assert_eq!(p.holds_in_galaxy(w.analytics, perm, now), member);
            }
            // Its scope covers the reads.
            assert!(!p.holds_in_galaxy(w.analytics, Perm::GalaxyMembersManage, now));
            let subject = p.effective_subject(now);
            let ingest = [(&w.ingest, [].as_slice())];
            let listed = visible_spaces(Who::User(&subject), ingest);
            assert_eq!(listed.len(), usize::from(member), "{}", user.name);
        }
    }
}

/// What an administrator holds in every galaxy waits for the fresh sign-in
/// on the dashboard, and what a galaxy role gives does not (DB-25 (3)).
#[tokio::test]
async fn the_dashboard_holds_every_galaxy_after_a_fresh_sign_in_only() {
    let w = world().await;
    w.member(w.finance, RulePrincipal::User(w.adm.id), Some("member"))
        .await;
    let (_, issued) = token_for(&w.hub, "adm").await;
    let signed_in = w.hub.auth.authenticate_bearer(&issued.value, None).await;
    let signed_in = signed_in.unwrap();
    let fresh = w.hub.now();
    let later = fresh + crate::dashboard::FRESH_SIGN_IN + 1;
    for (now, in_all) in [(fresh, true), (later, false)] {
        let holds = |galaxy| signed_in.holds_in_galaxy(galaxy, Perm::GalaxyOpen, now);
        assert_eq!(holds(w.analytics), in_all);
        assert!(holds(w.finance));
    }
    // Another credential does not wait.
    let session = w.hub.principal(&w.adm).await;
    assert!(session.holds_in_galaxy(w.analytics, Perm::GalaxyOpen, later));
}

/// What asks only for the server side reads no galaxy: it answers on a
/// database that has none of their tables.
#[tokio::test]
async fn the_questions_of_the_server_side_read_no_galaxy() {
    let hub = hub_with(AuthConfig {
        groups_may_hold_admin: true,
        ..config()
    })
    .await;
    let user = hub.user("pub", ServerRole::Publisher).await;
    testing_galaxies::undo(&hub.store).await.unwrap();
    let auth = &hub.auth;
    assert!(hub.store.galaxy_roles_of_user(user.id).await.is_err());
    assert!(!auth.user_holds_admin(&user).await.unwrap());
    assert!(!auth.user_may_ask_admin(&user).await.unwrap());
    let creates = auth
        .user_holds_server_permission(user.id, Perm::ServerSpacesCreate)
        .await;
    assert!(creates.unwrap());
}

/// An account's linked identity sets its groups of the provider when it
/// signs in, and a group may have a role of a wider reach than the actor's.
/// So the act counts all that the target's reach holds back.
#[tokio::test]
async fn a_linked_identity_may_wake_more_than_the_actor_gives() {
    let map = serde_json::json!({ "eng": "engineers" });
    let w = world_on(hub_with_provider_groups("viewer", map).await).await;
    let auth = &w.hub.auth;
    let adm = w.hub.principal(&w.adm).await;
    // The first sign-in makes the group, and an administrator gives it a
    // role that reaches everything.
    let corp = auth.provider("corp").unwrap().clone();
    let at_corp = |subject: &str| ExternalIdentity {
        provider: "corp".to_owned(),
        subject: subject.to_owned(),
        display_name: None,
        username: Some(subject.to_owned()),
        email: None,
        email_verified: false,
        groups: Some(vec!["eng".to_owned()]),
        auth_time: None,
    };
    let signs_in = async |subject: &str| {
        let who = at_corp(subject);
        auth.account_of(&corp, &who, addr("203.0.113.5"))
            .await
            .unwrap()
    };
    signs_in("ada").await;
    let engineers = w
        .hub
        .store
        .group_by_name("engineers")
        .await
        .unwrap()
        .unwrap();
    auth.set_group_role(&adm, engineers.id, engineers.revision, Some("publisher"))
        .await
        .unwrap();

    let new = NewRole {
        kind: RoleKind::Server,
        name: "narrow-manager".to_owned(),
        description: String::new(),
        permissions: vec!["server.users.manage".to_owned()],
        reach: Some("viewer".to_owned()),
        every_space: None,
    };
    let made = auth.create_role(&adm, new).await.unwrap();
    let narrow = w.hub.user("narrow", ServerRole::parse(&made.key).unwrap());
    let narrow = narrow.await;
    let sales = w.hub.space("sales", &w.adm, Visibility::Private).await;
    let by_rule = w.hub.user("by-rule", ServerRole::Viewer).await;
    let by_galaxy = w.hub.user("by-galaxy", ServerRole::Viewer).await;
    let nothing = w.hub.user("nothing", ServerRole::Viewer).await;
    let is = |user: &User| RulePrincipal::User(user.id);
    for (user, rule, role) in [
        (&narrow, SpaceRole::Viewer, "member"),
        (&w.mgr, SpaceRole::Owner, "owner"),
    ] {
        w.hub.grant(&sales, is(user), rule).await;
        w.member(w.analytics, is(user), Some(role)).await;
    }
    w.hub.grant(&sales, is(&by_rule), SpaceRole::Owner).await;
    w.member(w.analytics, is(&by_galaxy), Some("publisher"))
        .await;
    let narrow = w.hub.principal(&narrow).await;
    let mgr = w.hub.principal(&w.mgr).await;
    let held_now = async |user: &User| {
        let held = auth.holdings(user.id).await.unwrap();
        let of = |set: Option<&PermSet>| set.copied().unwrap_or_default();
        of(held.spaces.get(&sales.id)) | of(held.galaxies.get(&w.analytics))
    };
    for (user, waking) in [
        (&by_rule, Perm::SpaceDelete),
        (&by_galaxy, Perm::GalaxySpacesCreate),
    ] {
        let name = user.name.as_str();
        assert!(!held_now(user).await.contains(waking), "{name}");
        let linked = auth
            .link_identity(&narrow, user.id, "corp", name, false)
            .await;
        if linked.is_ok() {
            assert_eq!(signs_in(name).await.id, user.id);
            let held = held_now(user).await;
            panic!("{name}: linked, signed in, and holds {held:?}");
        }
        let refused = invalid_answer(ErrorCode::RoleTargetExceeds);
        let error = refused(linked.map(|_| ()).unwrap_err());
        assert!(error.message.contains(waking.name()), "{error}");
        let identities = w.hub.store.list_identities(user.id).await.unwrap();
        assert!(identities.is_empty(), "{name}");
        // Who holds as much may, and an administrator; and the sign-in does
        // wake it.
        for (actor, subject) in [(&mgr, name), (&adm, "another")] {
            let subject = format!("{name}-{subject}");
            auth.link_identity(actor, user.id, "corp", &subject, false)
                .await
                .unwrap();
        }
        let subject = format!("{name}-{name}");
        assert_eq!(signs_in(&subject).await.id, user.id);
        assert!(held_now(user).await.contains(waking), "{name}");
    }
    // Nothing is held back from this account. Then what the group gives is
    // what the actor lacks, until it gives nothing.
    let link = async || {
        let linked = auth.link_identity(&narrow, nothing.id, "corp", "nothing", false);
        linked.await.map(|_| ())
    };
    invalid_answer(ErrorCode::RoleNotHeld)(link().await.unwrap_err());
    let engineers = w.hub.store.group(engineers.id).await.unwrap().unwrap();
    auth.set_group_role(&adm, engineers.id, engineers.revision, None)
        .await
        .unwrap();
    link().await.unwrap();
}

// --------------------- linking an identity, and the provider's groups ----

/// A world whose provider `corp` puts who is in `eng` into `engineers`, and
/// that group, which gives nothing yet.
async fn world_with_engineers() -> (World, RulePrincipal) {
    let map = serde_json::json!({ "eng": "engineers" });
    let w = world_on(hub_with_provider_groups("viewer", map).await).await;
    w.hub.auth.prepare_providers().await.unwrap();
    let group = w.hub.store.group_by_name("engineers").await.unwrap();
    let engineers = RulePrincipal::Group(group.unwrap().id);
    (w, engineers)
}

/// The person with this subject signs in at `corp`, where they are in `eng`.
async fn signs_in_at_corp(w: &World, subject: &str) -> openseat_types::Result<User> {
    let auth = &w.hub.auth;
    let corp = auth.provider("corp").unwrap().clone();
    let who = in_eng(subject);
    auth.account_of(&corp, &who, addr("203.0.113.5")).await
}

/// What `corp` reports about the person with this subject.
fn in_eng(subject: &str) -> ExternalIdentity {
    ExternalIdentity {
        provider: "corp".to_owned(),
        subject: subject.to_owned(),
        display_name: None,
        username: Some(subject.to_owned()),
        email: None,
        email_verified: false,
        groups: Some(vec!["eng".to_owned()]),
        auth_time: None,
    }
}

/// What a group of a provider gives its members in these tests.
#[derive(Clone, Copy, Debug)]
enum Gives {
    ServerRole,
    GalaxyRole,
    SpaceRule,
    /// A galaxy role the manager may give, and with it a rule on the
    /// manager's own account that counts only for members of the galaxy.
    WokenRule,
}

impl Gives {
    fn gained(self) -> Perm {
        match self {
            Gives::ServerRole => Perm::ServerStatusRead,
            Gives::GalaxyRole => Perm::GalaxyMembersManage,
            Gives::SpaceRule | Gives::WokenRule => Perm::SpaceDelete,
        }
    }
}

async fn make_role(w: &World, kind: RoleKind, name: &str, permissions: &[&str]) -> String {
    let new = NewRole {
        kind,
        name: name.to_owned(),
        description: String::new(),
        permissions: permissions.iter().map(|p| (*p).to_owned()).collect(),
        reach: (kind == RoleKind::Server).then(|| "*".to_owned()),
        every_space: None,
    };
    let adm = w.hub.principal(&w.adm).await;
    w.hub.auth.create_role(&adm, new).await.unwrap().key
}

/// Lets the group give this, and answers the account manager of the case.
async fn let_give(w: &World, engineers: RulePrincipal, gives: Gives) -> User {
    let RulePrincipal::Group(id) = engineers else {
        panic!("a group");
    };
    match gives {
        Gives::ServerRole => {
            make_role(w, RoleKind::Server, "ops", &["server.status.read"]).await;
            let group = w.hub.store.group(id).await.unwrap().unwrap();
            let adm = w.hub.principal(&w.adm).await;
            let given = w
                .hub
                .auth
                .set_group_role(&adm, id, group.revision, Some("ops"));
            given.await.unwrap();
        }
        Gives::GalaxyRole => w.member(w.analytics, engineers, Some("admin")).await,
        Gives::SpaceRule => {
            let sales = w.hub.space("sales", &w.adm, Visibility::Private).await;
            w.hub.grant(&sales, engineers, SpaceRole::Owner).await;
        }
        Gives::WokenRule => {
            let door = galaxy_row(DOOR, "door", &[Perm::GalaxyOpen], None);
            w.hub.store.insert_role(&door).await.unwrap();
            w.hub.auth.load_roles().await.unwrap();
            w.member(w.analytics, engineers, Some(DOOR)).await;
            // Opens every galaxy, and is a member of none.
            let words = ["server.users.manage", "server.galaxies.manage"];
            let key = make_role(w, RoleKind::Server, "opener", &words).await;
            let opener = w.hub.user("opener", ServerRole::parse(&key).unwrap());
            let opener = opener.await;
            let is = RulePrincipal::User(opener.id);
            let store = &w.hub.store;
            let sales = w.hub.space("sales", &w.adm, Visibility::Private).await;
            w.hub.grant(&sales, is, SpaceRole::Owner).await;
            testing_galaxies::bind_rule(store, sales.id, is)
                .await
                .unwrap();
            testing_galaxies::give_to_galaxy(store, sales.id, w.analytics)
                .await
                .unwrap();
            return opener;
        }
    }
    w.mgr.clone()
}

/// Everything the account holds, wherever it holds it.
async fn holds_anywhere(w: &World, user: &User) -> PermSet {
    let held = w.hub.auth.holdings(user.id).await.unwrap();
    let within = held.spaces.values().chain(held.galaxies.values());
    within.fold(held.power.server, |all, set| all | *set)
}

/// An account manager links the identity of a person in a group of the
/// provider, to their own account or to another they manage. The person
/// signs in once, and the account would be in the group from then on.
#[tokio::test]
async fn linking_an_identity_is_no_way_up_through_the_providers_groups() {
    let mut ways_up = Vec::new();
    for (gives, own) in [
        (Gives::ServerRole, true),
        (Gives::ServerRole, false),
        (Gives::GalaxyRole, true),
        (Gives::GalaxyRole, false),
        (Gives::SpaceRule, true),
        (Gives::SpaceRule, false),
        // A rule on another account counts as held by it already
        // (`role.target_exceeds`).
        (Gives::WokenRule, true),
    ] {
        let case = format!("{gives:?}, own account: {own}");
        let (w, engineers) = world_with_engineers().await;
        let manager = let_give(&w, engineers, gives).await;
        let target = if own {
            manager.clone()
        } else {
            w.hub.user("other", ServerRole::Viewer).await
        };
        let before = holds_anywhere(&w, &target).await;
        assert!(!before.contains(gives.gained()), "{case}");
        let actor = w.hub.principal(&manager).await;
        let linked = w
            .hub
            .auth
            .link_identity(&actor, target.id, "corp", "ada", true)
            .await;
        let error = match linked {
            Ok(_) => {
                let signed_in = signs_in_at_corp(&w, "ada").await.unwrap();
                assert_eq!(signed_in.id, target.id, "{case}");
                let gained = holds_anywhere(&w, &target).await.difference(before);
                ways_up.push(format!("{case}: gained {}", gained.names().join(", ")));
                continue;
            }
            Err(error) => invalid_answer(ErrorCode::RoleNotHeld)(error),
        };
        // It says what is missing and why a link asks for it, and does not
        // name the galaxy or the space.
        assert!(error.message.contains(gives.gained().name()), "{error}");
        assert!(error.message.contains("`corp`"), "{error}");
        for hidden in ["analytics", "sales"] {
            assert!(!error.message.contains(hidden), "{error}");
        }
        let denied = w.hub.events.details("role.denied");
        assert_eq!(denied.len(), 1, "{case}: {denied:?}");
        assert_eq!(denied[0]["act"], "user.link_identity", "{case}");
        assert_eq!(denied[0]["target"], target.name, "{case}");
        // Nothing was written, the password included.
        let identities = w.hub.store.list_identities(target.id).await.unwrap();
        assert!(identities.is_empty(), "{case}");
        assert!(w.row(&target).await.password_hash.is_some(), "{case}");
    }
    assert!(ways_up.is_empty(), "{ways_up:#?}");
}

/// An administrator may give all of it, by a sign-in and not by a token
/// that covers less.
#[tokio::test]
async fn an_administrator_links_whatever_the_providers_groups_give() {
    for gives in [
        Gives::ServerRole,
        Gives::GalaxyRole,
        Gives::SpaceRule,
        Gives::WokenRule,
    ] {
        let (w, engineers) = world_with_engineers().await;
        let_give(&w, engineers, gives).await;
        let auth = &w.hub.auth;
        let adm = w.hub.principal(&w.adm).await;
        let other = w.hub.user("other", ServerRole::Viewer).await;
        let token = w.token(&adm, "server.users.manage").await;
        let narrow = auth.authenticate_bearer(&token.value, None).await.unwrap();
        let refused = auth
            .link_identity(&narrow, other.id, "corp", "ada", false)
            .await;
        invalid_answer(ErrorCode::RoleNotHeld)(refused.map(|_| ()).unwrap_err());
        for (user, subject) in [(&other, "ada"), (&w.adm, "eve")] {
            auth.link_identity(&adm, user.id, "corp", subject, false)
                .await
                .unwrap();
            assert_eq!(signs_in_at_corp(&w, subject).await.unwrap().id, user.id);
        }
    }
}

/// Of a role made a moment ago on another node nobody can say what it holds,
/// so only an administrator links.
#[tokio::test]
async fn a_provider_group_with_a_role_not_known_here_is_for_an_administrator() {
    let (w, engineers) = world_with_engineers().await;
    let late = w.role_of_another_node().await;
    w.member(w.analytics, engineers, Some(late)).await;
    let mgr = w.hub.principal(&w.mgr).await;
    let adm = w.hub.principal(&w.adm).await;
    let auth = &w.hub.auth;
    let refused = auth
        .link_identity(&mgr, w.mgr.id, "corp", "ada", false)
        .await;
    invalid_answer(ErrorCode::RoleNotFound)(refused.map(|_| ()).unwrap_err());
    auth.link_identity(&adm, w.mgr.id, "corp", "ada", false)
        .await
        .unwrap();
}

/// Without its last identity of a provider, an account is in none of the
/// provider's groups: no later sign-in could take it out of them, and what
/// they are given later is for whom the provider vouches.
#[tokio::test]
async fn an_unlinked_account_leaves_the_providers_groups() {
    let (w, engineers) = world_with_engineers().await;
    let RulePrincipal::Group(id) = engineers else {
        panic!("a group");
    };
    let auth = &w.hub.auth;
    let adm = w.hub.principal(&w.adm).await;
    let local = w.hub.group("local-team", &[&w.plain]).await;
    let mut linked = Vec::new();
    for subject in ["eve", "eve-too"] {
        let identity = auth
            .link_identity(&adm, w.plain.id, "corp", subject, false)
            .await
            .unwrap();
        linked.push(identity.id);
        let signed_in = signs_in_at_corp(&w, subject).await.unwrap();
        assert_eq!(signed_in.id, w.plain.id);
    }
    // Opened by the group alone, and answered from the cache.
    let lab = w.hub.space("lab", &w.adm, Visibility::Private).await;
    w.hub.grant(&lab, engineers, SpaceRole::Viewer).await;
    let signed_in = w.hub.sign_in(&w.plain.name).await;
    let session = w.hub.content_session(&signed_in, &lab).await;
    let viewer = auth.cache().session(&session).await.unwrap();
    let at = w.hub.at(&lab).await;
    let opens = async || auth.cache().may_open(Visitor::Viewer(&viewer), at).await;
    assert_eq!(opens().await, AccessDecision::Allow);

    // The provider still vouches by the other identity.
    auth.unlink_identity(&adm, w.plain.id, linked[0])
        .await
        .unwrap();
    assert!(w.members(id).await.contains(&w.plain.id));
    assert_eq!(opens().await, AccessDecision::Allow);

    auth.unlink_identity(&adm, w.plain.id, linked[1])
        .await
        .unwrap();
    assert!(!w.members(id).await.contains(&w.plain.id));
    assert_eq!(w.members(local.id).await, [w.plain.id]);
    assert_eq!(opens().await, AccessDecision::Deny);
    let events = w.hub.events.details("user.identity_unlinked");
    let left: Vec<_> = events.iter().map(|e| e["groups_left"].clone()).collect();
    let none = serde_json::json!([]);
    assert_eq!(left, [none, serde_json::json!(["engineers"])]);

    // What the group is given now does not reach the account.
    let_give(&w, engineers, Gives::ServerRole).await;
    let held = auth.holdings(w.plain.id).await.unwrap();
    assert!(!held.power.server.contains(Gives::ServerRole.gained()));
}

/// A sign-in that has read its identity when the identity is unlinked fails,
/// and does not put the account back into the provider's groups.
#[tokio::test]
async fn a_sign_in_whose_identity_is_unlinked_meanwhile_fails() {
    let (w, engineers) = world_with_engineers().await;
    let RulePrincipal::Group(id) = engineers else {
        panic!("a group");
    };
    let adm = w.hub.principal(&w.adm).await;
    let auth = &w.hub.auth;
    let link = auth.link_identity(&adm, w.plain.id, "corp", "eve", false);
    let linked = link.await.unwrap();
    let map = serde_json::json!({ "eng": "engineers" });
    let config = config_with_provider("viewer", map);
    let (slow, store) = w.hub.faulty_with(config).await;
    store.hold("set_groups_of_user_from", 1);
    let corp = slow.provider("corp").unwrap().clone();
    let who = in_eng("eve");
    let (signed_in, ()) = tokio::join!(slow.account_of(&corp, &who, addr("203.0.113.5")), async {
        while store.held("set_groups_of_user_from") == 0 {
            tokio::task::yield_now().await;
        }
        auth.unlink_identity(&adm, w.plain.id, linked.id)
            .await
            .unwrap();
        store.let_go("set_groups_of_user_from");
    });
    assert_eq!(w.members(id).await, []);
    assert!(signed_in.is_err());
    assert_eq!(w.hub.events.count("user.groups_replaced"), 0);
}

/// AC-19: who is an administrator only through a provider's group does not
/// leave `admin` by unlinking their own last identity there.
#[tokio::test]
async fn an_administrator_does_not_unlink_the_admin_role_from_themselves() {
    let map = serde_json::json!({ "eng": "engineers", "ops": "operators" });
    let hub = hub_with(AuthConfig {
        groups_may_hold_admin: true,
        ..config_with_provider("viewer", map)
    });
    let w = world_on(hub.await).await;
    let auth = &w.hub.auth;
    auth.prepare_providers().await.unwrap();
    let adm = w.hub.principal(&w.adm).await;
    // Both groups of the provider give it: without one, the other still
    // would, but both go.
    for name in ["engineers", "operators"] {
        let group = w.hub.store.group_by_name(name).await.unwrap().unwrap();
        auth.set_group_role(&adm, group.id, group.revision, Some("admin"))
            .await
            .unwrap();
    }
    let corp = auth.provider("corp").unwrap().clone();
    let mut linked = Vec::new();
    for (user, subject) in [
        (&w.plain, "eve"),
        (&w.plain, "eve-too"),
        (&w.adm, "ada"),
        (&w.gmem, "bob"),
    ] {
        let link = auth.link_identity(&adm, user.id, "corp", subject, false);
        linked.push(link.await.unwrap().id);
        let who = ExternalIdentity {
            groups: Some(vec!["eng".to_owned(), "ops".to_owned()]),
            ..in_eng(subject)
        };
        let signed_in = auth.account_of(&corp, &who, addr("203.0.113.5"));
        assert_eq!(signed_in.await.unwrap().id, user.id);
    }
    let admin_of = async |user: &User| {
        let row = w.row(user).await;
        auth.user_holds_admin(&row).await.unwrap()
    };
    let eve = w.hub.principal(&w.plain).await;
    // One of two identities takes nothing.
    auth.unlink_identity(&eve, w.plain.id, linked[0])
        .await
        .unwrap();
    let last = auth.unlink_identity(&eve, w.plain.id, linked[1]).await;
    assert!(admin_of(&w.plain).await);
    assert_eq!(last.unwrap_err().code, ErrorCode::UserSelfLockout);
    let left = w.hub.store.list_identities(w.plain.id).await.unwrap();
    assert_eq!(left.len(), 1);
    // Somebody else's, and one's own beside a role of one's own.
    auth.unlink_identity(&eve, w.gmem.id, linked[3])
        .await
        .unwrap();
    assert!(!admin_of(&w.gmem).await);
    let adm = w.hub.principal(&w.adm).await;
    auth.unlink_identity(&adm, w.adm.id, linked[2])
        .await
        .unwrap();
    assert!(admin_of(&w.adm).await);
    // Another administrator may take it.
    auth.unlink_identity(&adm, w.plain.id, linked[1])
        .await
        .unwrap();
    assert!(!admin_of(&w.plain).await);
}

/// Without a map, or with groups that give nothing, a link asks what it
/// always did. What a group is given later is the provider's to hand out,
/// and a link that is there already is not asked for again.
#[tokio::test]
async fn a_provider_whose_groups_give_nothing_asks_nothing_more() {
    // A group of the map's name that is not the provider's: no sign-in puts
    // anybody into it.
    let map = serde_json::json!({ "eng": "engineers" });
    let w = world_on(hub_with_provider_groups("viewer", map).await).await;
    let local = w.hub.group("engineers", &[]).await;
    w.member(w.analytics, RulePrincipal::Group(local.id), Some("admin"))
        .await;
    let mgr = w.hub.principal(&w.mgr).await;
    let linked = w
        .hub
        .auth
        .link_identity(&mgr, w.mgr.id, "corp", "ada", false);
    linked.await.unwrap();
    assert!(signs_in_at_corp(&w, "ada").await.is_err());
    assert!(w.members(local.id).await.is_empty());

    // Groups that no map names, however much they give.
    let w = world_on(hub_with_provider_groups("viewer", serde_json::json!({})).await).await;
    let staff = w.hub.group("staff", &[]).await;
    w.member(w.analytics, RulePrincipal::Group(staff.id), Some("admin"))
        .await;
    let mgr = w.hub.principal(&w.mgr).await;
    let auth = &w.hub.auth;
    for (user, subject) in [(&w.mgr, "ada"), (&w.plain, "eve")] {
        auth.link_identity(&mgr, user.id, "corp", subject, false)
            .await
            .unwrap();
    }

    let (w, engineers) = world_with_engineers().await;
    let mgr = w.hub.principal(&w.mgr).await;
    let auth = &w.hub.auth;
    let link = async |user: &User, subject: &str, remove| {
        let done = auth.link_identity(&mgr, user.id, "corp", subject, remove);
        done.await.map(|identity| identity.id)
    };
    let own = link(&w.mgr, "ada", false).await.unwrap();
    link(&w.plain, "eve", false).await.unwrap();
    w.member(w.analytics, engineers, Some("admin")).await;
    assert_eq!(link(&w.mgr, "ada", true).await.unwrap(), own);
    assert!(w.row(&w.mgr).await.password_hash.is_none());
    let more = link(&w.mgr, "bob", false).await.map(|_| ()).unwrap_err();
    invalid_answer(ErrorCode::RoleNotHeld)(more);
}

/// A manager who holds what the group gives, in the same places, may link.
#[tokio::test]
async fn a_manager_who_holds_what_the_providers_groups_give_links() {
    let (w, engineers) = world_with_engineers().await;
    let RulePrincipal::Group(id) = engineers else {
        panic!("a group");
    };
    for gives in [Gives::ServerRole, Gives::GalaxyRole, Gives::SpaceRule] {
        let_give(&w, engineers, gives).await;
    }
    let words = ["server.users.manage", "server.status.read"];
    let key = make_role(&w, RoleKind::Server, "lead", &words).await;
    let lead = w.hub.user("lead", ServerRole::parse(&key).unwrap()).await;
    let is = RulePrincipal::User(lead.id);
    let sales = w.hub.store.space_by_name("sales").await.unwrap().unwrap();
    let other = w.hub.user("other", ServerRole::Viewer).await;
    let auth = &w.hub.auth;
    let link = async |user: &User, subject: &str| {
        let actor = w.hub.principal(&lead).await;
        let done = auth.link_identity(&actor, user.id, "corp", subject, false);
        done.await.map(|_| ())
    };
    // One of the two is not enough.
    w.member(w.analytics, is, Some("admin")).await;
    invalid_answer(ErrorCode::RoleNotHeld)(link(&lead, "ada").await.unwrap_err());
    w.hub.grant(&sales, is, SpaceRole::Owner).await;
    for (user, subject) in [(&lead, "ada"), (&other, "eve")] {
        link(user, subject).await.unwrap();
        let signed_in = signs_in_at_corp(&w, subject).await.unwrap();
        assert_eq!(signed_in.id, user.id);
        assert!(w.members(id).await.contains(&user.id));
    }
}

/// AC-45 over the acts on an identity: what the target's reach holds back
/// counts in each, in a space and in a galaxy, by the account's own rule or
/// role and by a group's, for a session and for a narrow token.
#[tokio::test]
async fn every_act_on_an_identity_counts_what_is_held_back() {
    const ACTS: [&str; 4] = ["reset", "link", "unlink", "token"];
    let map = serde_json::json!({});
    let w = world_on(hub_with_provider_groups("viewer", map).await).await;
    let auth = &w.hub.auth;
    let adm = w.hub.principal(&w.adm).await;
    let new = NewRole {
        kind: RoleKind::Server,
        name: "keeper".to_owned(),
        description: String::new(),
        permissions: vec!["server.users.manage".to_owned()],
        reach: Some("*".to_owned()),
        every_space: None,
    };
    let made = auth.create_role(&adm, new).await.unwrap();
    let role = ServerRole::parse(&made.key).unwrap();
    let lesser = w.hub.user("lesser", role).await;
    let equal = w.hub.user("equal", role).await;
    let sales = w.hub.space("sales", &w.adm, Visibility::Private).await;
    // What an actor or a target has: a rule of the space, or a role in the
    // galaxy.
    let give = async |to: RulePrincipal, in_space: bool, more: bool| {
        if in_space {
            let role = if more {
                SpaceRole::Owner
            } else {
                SpaceRole::Viewer
            };
            w.hub.grant(&sales, to, role).await;
        } else {
            let role = if more { "publisher" } else { "member" };
            w.member(w.analytics, to, Some(role)).await;
        }
    };
    for in_space in [true, false] {
        give(RulePrincipal::User(lesser.id), in_space, false).await;
        give(RulePrincipal::User(equal.id), in_space, true).await;
    }
    let session = w.hub.principal(&lesser).await;
    let equal = w.hub.principal(&equal).await;
    let words = ["server.users.manage", "read"];
    let token = Principal {
        session: None,
        scopes: Some(
            words
                .iter()
                .map(|s| ScopeEntry::parse_stored(s).unwrap())
                .collect(),
        ),
        ..session.clone()
    };
    let act = async |what: &str, actor: &Principal, target: &User| {
        let row = w.row(target).await;
        let done = match what {
            "reset" => {
                let done = auth.reset_password(actor, row.id, row.revision).await;
                done.map(|_| ())
            }
            "link" => {
                let subject = format!("{}-{}", actor.user.name, row.name);
                let done = auth.link_identity(actor, row.id, "corp", &subject, false);
                done.await.map(|_| ())
            }
            "unlink" => auth.unlink_identity(actor, row.id, IdentityId::new()).await,
            // Only `admin` holds `server.tokens.manage`: for anybody else the
            // check of `create_token` is asked by itself.
            _ if actor.role != ServerRole::Admin => {
                auth.require_target_within_account(
                    actor,
                    row.id,
                    &row.name,
                    Act::Identity,
                    "token.create",
                )
                .await
            }
            _ => {
                let new = NewToken {
                    label: "t".to_owned(),
                    scopes: vec![ScopeEntry::parse_stored("read").unwrap()],
                    expires_at: None,
                    user: Some(row.id),
                };
                auth.create_token(actor, new).await.map(|_| ())
            }
        };
        done.map_err(|e| e.code)
    };
    let mut rows = 0;
    let mut passed = Vec::new();
    for in_space in [true, false] {
        for by_group in [false, true] {
            let name = format!("in-space-{in_space}-by-group-{by_group}");
            let target = w.hub.user(&name, ServerRole::Viewer).await;
            let to = if by_group {
                let team = w.hub.group(&format!("team-{name}"), &[&target]).await;
                RulePrincipal::Group(team.id)
            } else {
                RulePrincipal::User(target.id)
            };
            give(to, in_space, true).await;
            for what in ACTS {
                for (with, actor) in [("a session", &session), ("a token", &token)] {
                    rows += 1;
                    match act(what, actor, &target).await {
                        Err(ErrorCode::RoleTargetExceeds) => {}
                        other => passed.push(format!("{name}, {what} with {with}: {other:?}")),
                    }
                }
            }
            // Who holds as much may.
            for actor in [&equal, &adm] {
                for what in ACTS {
                    let done = act(what, actor, &target).await;
                    assert_eq!(done, Ok(()), "{name}, {what} by {}", actor.user.name);
                }
            }
        }
    }
    assert_eq!(rows, 2 * 2 * 4 * 2);
    assert!(passed.is_empty(), "{} rows: {passed:#?}", passed.len());
}
