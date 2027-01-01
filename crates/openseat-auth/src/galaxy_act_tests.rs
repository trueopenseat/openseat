//! The acts on galaxies and on galaxy roles: who may do each, what is
//! refused and in which words, and that a refusal writes nothing.

use crate::access::{self, SpaceAccess};
use crate::admin::UserChange;
use crate::dashboard_tests::token_for;
use crate::galaxies::{NewGalaxy, Ownerless};
use crate::galaxy_tests::{World, invalid_answer, world, world_on};
use crate::recipients::StoreRecipients;
use crate::roles::{NewRole, RoleChange};
use crate::testing::{addr, config, hub, hub_with};
use crate::token::NewToken;
use crate::{GalaxyRoleChange, NewGalaxyRole, Principal};
use openseat_store::model::{
    AccessRule, Galaxy, GalaxyMember, Group, MoveTo, Owner, Principal as RulePrincipal, RolePerms,
    ServerRole, Space, SpaceOffer, SpaceRole, User,
};
use openseat_store::repo::{AccessRepo, GalaxyRepo, GroupRepo, RoleRepo, SpaceRepo, UserRepo};
use openseat_store::testing_faults::Faulty;
use openseat_store::testing_galaxies;
use openseat_types::api::galaxies::PutBounds;
use openseat_types::api::tokens::ScopeEntry;
use openseat_types::id::{ContentSessionId, GalaxyId, SpaceId, UserId};
use openseat_types::mail::MailRole;
use openseat_types::permissions::{Perm, PermSet, RoleKind};
use openseat_types::ports::{
    AccessDecision, Credential, Recipients, SessionScope, Viewer, Visitor,
};
use openseat_types::project::Visibility;
use openseat_types::{ErrorCode, Result};
use std::sync::Arc;

/// Waits until the store holds a call of the method.
async fn is_held(store: &Faulty, method: &str) {
    while store.held(method) == 0 {
        tokio::task::yield_now().await;
    }
}

fn named(name: &str) -> NewGalaxy {
    NewGalaxy {
        name: name.parse().unwrap(),
        title: None,
        description: None,
        owner: None,
    }
}

fn user(user: &User) -> RulePrincipal {
    RulePrincipal::User(user.id)
}

fn code<T>(answer: Result<T>) -> std::result::Result<(), ErrorCode> {
    answer.map(|_| ()).map_err(|e| e.code)
}

/// The same person with a token of these scopes.
fn scoped(actor: &Principal, scopes: &[&str]) -> Principal {
    let parse = |s: &&str| ScopeEntry::parse_stored(s).unwrap();
    Principal {
        scopes: Some(scopes.iter().map(parse).collect()),
        ..actor.clone()
    }
}

fn texts(all: &[&str]) -> Vec<String> {
    all.iter().map(|p| (*p).to_owned()).collect()
}

fn galaxy_role(name: &str, permissions: &[&str], space_role: Option<&str>) -> NewGalaxyRole {
    NewGalaxyRole {
        name: name.to_owned(),
        description: String::new(),
        permissions: texts(permissions),
        space_role: space_role.map(str::to_owned),
    }
}

fn role_of(kind: RoleKind, name: &str, permissions: &[&str], reach: Option<&str>) -> NewRole {
    NewRole {
        kind,
        name: name.to_owned(),
        description: String::new(),
        permissions: texts(permissions),
        reach: reach.map(str::to_owned),
        every_space: None,
    }
}

impl World {
    async fn galaxy(&self, id: GalaxyId) -> Galaxy {
        self.hub.store.galaxy(id).await.unwrap().unwrap()
    }

    async fn seat(&self, galaxy: GalaxyId, who: RulePrincipal) -> Option<GalaxyMember> {
        let members = self.hub.store.galaxy_members(galaxy).await.unwrap();
        members.into_iter().find(|m| m.principal == who)
    }

    async fn role_in(&self, galaxy: GalaxyId, who: RulePrincipal) -> Option<String> {
        self.seat(galaxy, who).await.map(|m| m.role)
    }

    /// That the check without the act answered as the act does, and that it
    /// wrote nothing.
    fn same_answer<A, B>(checked: &Result<A>, made: &Result<B>) {
        let said = |e: &openseat_types::Error| (e.code, e.message.clone());
        assert_eq!(
            checked.as_ref().map(|_| ()).map_err(said),
            made.as_ref().map(|_| ()).map_err(said)
        );
    }

    /// Gives the role by the act, on the revision stored now.
    async fn put(
        &self,
        actor: &Principal,
        galaxy: GalaxyId,
        who: RulePrincipal,
        role: &str,
    ) -> Result<GalaxyMember> {
        let was = self.seat(galaxy, who).await;
        let expected = was.as_ref().map_or(0, |m| m.revision);
        let auth = &self.hub.auth;
        let checked = auth.check_galaxy_member(actor, galaxy, who, Some(role));
        let checked = checked.await;
        assert_eq!(self.seat(galaxy, who).await, was);
        let made = auth
            .put_galaxy_member(actor, galaxy, who, role, expected)
            .await;
        Self::same_answer(&checked, &made);
        made
    }

    async fn remove(&self, actor: &Principal, galaxy: GalaxyId, who: RulePrincipal) -> Result<()> {
        let was = self.seat(galaxy, who).await;
        let expected = was.as_ref().map_or(0, |m| m.revision);
        let auth = &self.hub.auth;
        let checked = auth.check_galaxy_member(actor, galaxy, who, None).await;
        assert_eq!(self.seat(galaxy, who).await, was);
        let made = auth
            .remove_galaxy_member(actor, galaxy, who, expected)
            .await;
        Self::same_answer(&checked, &made);
        made
    }

    async fn set_members(
        &self,
        actor: &Principal,
        group: &Group,
        members: &[UserId],
    ) -> Result<()> {
        let row = self.hub.store.group(group.id).await.unwrap().unwrap();
        let auth = &self.hub.auth;
        auth.update_group(actor, row.id, row.revision, &row.name, members)
            .await
            .map(|_| ())
    }

    async fn set_role(&self, actor: &Principal, who: &User, role: ServerRole) -> Result<User> {
        let row = self.row(who).await;
        let change = UserChange {
            role: Some(role),
            ..UserChange::default()
        };
        self.hub
            .auth
            .update_user(actor, row.id, row.revision, change)
            .await
    }

    async fn change_role(
        &self,
        actor: &Principal,
        name: &str,
        change: GalaxyRoleChange,
    ) -> Result<()> {
        let store = &self.hub.store;
        let row = store.role_by_name(RoleKind::Galaxy, name).await.unwrap();
        let auth = &self.hub.auth;
        auth.update_galaxy_role(actor, name, None, row.unwrap().revision, change)
            .await
            .map(|_| ())
    }

    async fn change_space_or_server_role(
        &self,
        actor: &Principal,
        kind: RoleKind,
        name: &str,
        change: RoleChange,
    ) -> Result<()> {
        let row = self.hub.store.role_by_name(kind, name).await.unwrap();
        let auth = &self.hub.auth;
        auth.update_role(actor, kind, name, row.unwrap().revision, change)
            .await
            .map(|_| ())
    }
}

#[tokio::test]
async fn who_makes_a_galaxy_and_who_owns_it() {
    let mut config = config();
    config.galaxies.max = 5;
    config.galaxies.reserved_names = texts(&["payroll"]);
    config.galaxies.default_bounds.max_spaces = 7;
    config.galaxies.default_bounds.max_volumes = 3;
    let w = world_on(hub_with(config).await).await;
    let auth = &w.hub.auth;
    let adm = w.hub.principal(&w.adm).await;
    let off = w.hub.user("off", ServerRole::Publisher).await;
    let row = w.row(&off).await;
    let disabled = UserChange {
        disabled: Some(true),
        ..UserChange::default()
    };
    auth.update_user(&adm, row.id, row.revision, disabled)
        .await
        .unwrap();
    let nobody = UserId::new();
    w.hub.space("taken--x", &w.adm, Visibility::Private).await;

    // Who may not make one, and a token that does not cover it.
    let plain = w.hub.principal(&w.plain).await;
    for actor in [&plain, &scoped(&adm, &["deploy"])] {
        let made = auth.create_galaxy(actor, named("research")).await;
        assert_eq!(code(made), Err(ErrorCode::AuthForbidden));
    }
    let long = |n| Some("x".repeat(n));
    let with = |change: fn(&mut NewGalaxy)| {
        let mut new = named("research");
        change(&mut new);
        new
    };
    let of = |owner| NewGalaxy {
        owner: Some(owner),
        ..named("research")
    };
    for (what, new, want, says) in [
        (
            "reserved",
            named("admin"),
            ErrorCode::RequestInvalid,
            "reserved",
        ),
        (
            "payroll",
            named("payroll"),
            ErrorCode::RequestInvalid,
            "reserved",
        ),
        (
            "a control character",
            with(|n| n.title = Some("a\nb".to_owned())),
            ErrorCode::RequestInvalid,
            "title",
        ),
        (
            "a long title",
            NewGalaxy {
                title: long(101),
                ..named("research")
            },
            ErrorCode::RequestInvalid,
            "title",
        ),
        (
            "a long description",
            NewGalaxy {
                description: long(1001),
                ..named("research")
            },
            ErrorCode::RequestInvalid,
            "description",
        ),
        (
            "a disabled owner",
            of(off.id),
            ErrorCode::RequestInvalid,
            "disabled",
        ),
        (
            "no such owner",
            of(nobody),
            ErrorCode::RequestInvalid,
            "disabled",
        ),
        (
            "a name in use",
            named("analytics"),
            ErrorCode::ConflictNameTaken,
            "analytics",
        ),
        (
            "an address",
            named("taken"),
            ErrorCode::ConflictAddressTaken,
            "taken--",
        ),
    ] {
        let error = auth.create_galaxy(&adm, new).await.expect_err(what);
        assert_eq!(error.code, want, "{what}: {error}");
        assert!(error.message.contains(says), "{what}: {error}");
    }
    assert_eq!(w.hub.store.list_galaxies().await.unwrap().len(), 2);
    assert_eq!(w.hub.events.count("galaxy.created"), 0);

    // For another account: that account is the one member.
    let new = NewGalaxy {
        title: Some("Research".to_owned()),
        description: Some("two\nlines".to_owned()),
        owner: Some(w.gown.id),
        ..named("research")
    };
    let made = auth.create_galaxy(&adm, new).await.unwrap();
    assert_eq!(made, w.galaxy(made.id).await);
    assert_eq!(made.control_revision, 1);
    assert_eq!((made.title.as_str(), made.revision), ("Research", 1));
    assert_eq!((made.bounds.max_spaces, made.bounds.max_volumes), (7, 3));
    let members = w.hub.store.galaxy_members(made.id).await.unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].principal, user(&w.gown));
    assert_eq!(
        (members[0].role.as_str(), members[0].direct_owner),
        ("owner", true)
    );
    // The owner's cached power is read again.
    let gown = w.hub.principal(&w.gown).await;
    auth.edit_galaxy(&gown, made.id, 1, Some("R".to_owned()), None)
        .await
        .unwrap();
    // Nobody named: the actor.
    let own = auth.create_galaxy(&adm, named("ops")).await.unwrap();
    assert_eq!(w.role_in(own.id, user(&w.adm)).await.unwrap(), "owner");
    let details = w.hub.events.details("galaxy.created");
    assert_eq!(details.len(), 2);
    assert_eq!(details[0]["galaxy_id"], made.id.to_string());
    assert_eq!(details[0]["galaxy"], "research");
    assert_eq!(details[0]["owner"], "gown");
    assert_eq!(details[1]["owner"], "adm");

    // The most there may be.
    auth.create_galaxy(&adm, named("fifth")).await.unwrap();
    let error = auth.create_galaxy(&adm, named("sixth")).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::GalaxyAtLimit);
    assert!(error.message.contains("5 galaxies"), "{error}");
}

#[tokio::test]
async fn only_an_owner_makes_owners() {
    let w = world().await;
    let gadm = w.hub.principal(&w.gadm).await;
    let g = w.analytics;
    let not_held = Err(ErrorCode::RoleNotHeld);
    assert_eq!(
        code(w.put(&gadm, g, user(&w.plain), "owner").await),
        not_held
    );
    assert_eq!(w.role_in(g, user(&w.plain)).await, None);
    for role in ["admin", "publisher", "member"] {
        w.put(&gadm, g, user(&w.plain), role).await.unwrap();
        assert_eq!(w.role_in(g, user(&w.plain)).await.unwrap(), role);
    }
    // The role that is taken counts as the one that is given does.
    assert_eq!(
        code(w.put(&gadm, g, user(&w.gown), "member").await),
        not_held
    );
    assert_eq!(code(w.remove(&gadm, g, user(&w.gown)).await), not_held);
    assert_eq!(w.role_in(g, user(&w.gown)).await.unwrap(), "owner");
    // Not by a step in between either: `gadm` cannot make itself an owner.
    assert_eq!(
        code(w.put(&gadm, g, user(&w.gadm), "owner").await),
        not_held
    );

    let gown = w.hub.principal(&w.gown).await;
    let last = Err(ErrorCode::GalaxyLastOwner);
    assert_eq!(code(w.remove(&gown, g, user(&w.gown)).await), last);
    assert_eq!(code(w.put(&gown, g, user(&w.gown), "member").await), last);
    assert_eq!(w.role_in(g, user(&w.gown)).await.unwrap(), "owner");
    let made = w.put(&gown, g, user(&w.plain), "owner").await.unwrap();
    assert!(made.direct_owner);
    w.remove(&gown, g, user(&w.gown)).await.unwrap();
    assert_eq!(w.role_in(g, user(&w.gown)).await, None);
    // What is gone is gone at the next request.
    let gown = w.hub.principal(&w.gown).await;
    let error = w.put(&gown, g, user(&w.gmem), "admin").await.unwrap_err();
    assert_eq!(error.code, ErrorCode::GalaxyNotFound);

    let adm = w.hub.principal(&w.adm).await;
    assert_eq!(code(w.remove(&adm, g, user(&w.plain)).await), last);
    w.put(&adm, g, user(&w.gown), "owner").await.unwrap();
    w.put(&adm, g, user(&w.plain), "member").await.unwrap();
    w.remove(&adm, g, user(&w.plain)).await.unwrap();

    let details = w.hub.events.details("galaxy.member_changed");
    assert_eq!(details.len(), 8);
    assert_eq!(details[1]["galaxy_id"], g.to_string());
    assert_eq!(details[1]["kind"], "user");
    assert_eq!(details[1]["name"], "pub-plain");
    assert_eq!(details[1]["role_old"]["key"], "admin");
    assert_eq!(details[1]["role_new"]["name"], "publisher");
    assert!(details[7]["role_new"].is_null());
    // A role that another node made is not known here: an administrator
    // takes it away, and nobody else.
    let late = w.role_of_another_node().await;
    w.member(g, user(&w.plain), Some(late)).await;
    let gown = w.hub.principal(&w.gown).await;
    let error = w.remove(&gown, g, user(&w.plain)).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RoleNotFound);
    let adm = w.hub.principal(&w.adm).await;
    w.remove(&adm, g, user(&w.plain)).await.unwrap();
}

/// DL-8: who manages the members of a galaxy without a space gives no role
/// that would open the spaces it gets later.
#[tokio::test]
async fn a_galaxy_without_a_space_is_no_way_to_its_admin_role() {
    let w = world().await;
    let auth = &w.hub.auth;
    let adm = w.hub.principal(&w.adm).await;
    let door = ["galaxy.open", "galaxy.members.manage"];
    auth.create_galaxy_role(&adm, galaxy_role("door", &door, None))
        .await
        .unwrap();
    let g = w.finance;
    assert_eq!(w.hub.store.galaxy_counts(g).await.unwrap().spaces, 0);
    let holder = w.hub.user("holder", ServerRole::Publisher).await;
    w.put(&adm, g, user(&holder), "door").await.unwrap();
    let actor = w.hub.principal(&holder).await;
    for who in [&w.plain, &holder] {
        let was = w.role_in(g, user(who)).await;
        for role in ["owner", "admin", "publisher", "member"] {
            let refused = code(w.put(&actor, g, user(who), role).await);
            assert_eq!(refused, Err(ErrorCode::RoleNotHeld), "{role}");
        }
        assert_eq!(w.role_in(g, user(who)).await, was);
    }
    // What it holds itself it gives.
    w.put(&actor, g, user(&w.plain), "door").await.unwrap();
}

/// Whoever may not open a galaxy is told what is told of none; who opens it
/// and lacks the permission is told which.
#[tokio::test]
async fn a_refusal_does_not_say_that_a_galaxy_exists() {
    let w = world().await;
    let auth = &w.hub.auth;
    let plain = w.hub.principal(&w.plain).await;
    let gmem = w.hub.principal(&w.gmem).await;
    let who = user(&w.gown);
    let acts = async |actor: &Principal, id: GalaxyId| {
        let bounds = PutBounds::default();
        [
            auth.edit_galaxy(actor, id, 9, None, None).await.map(|_| ()),
            auth.delete_galaxy(actor, id, 9).await,
            auth.put_galaxy_member(actor, id, who, "no-role", 9)
                .await
                .map(|_| ()),
            auth.remove_galaxy_member(actor, id, who, 9).await,
            auth.set_galaxy_bounds(actor, id, 9, bounds)
                .await
                .map(|_| ()),
        ]
        .map(|answer| answer.unwrap_err())
    };
    let hidden = acts(&plain, w.analytics).await;
    let missing = acts(&plain, GalaxyId::new()).await;
    for (hidden, missing) in hidden.iter().zip(&missing) {
        assert_eq!(
            (hidden.code, &hidden.message),
            (missing.code, &missing.message)
        );
    }
    for error in &hidden[..4] {
        assert_eq!(error.code, ErrorCode::GalaxyNotFound);
    }
    assert_eq!(hidden[4].code, ErrorCode::AuthForbidden);
    let open = acts(&gmem, w.analytics).await;
    for (error, perm) in open.iter().zip([
        "galaxy.settings.edit",
        "galaxy.delete",
        "galaxy.members.manage",
        "galaxy.members.manage",
        "server.galaxies.manage",
    ]) {
        assert_eq!(error.code, ErrorCode::AuthForbidden, "{error}");
        assert!(error.message.contains(perm), "{error}");
    }
    // An administrator is told that there is none.
    let adm = w.hub.principal(&w.adm).await;
    for error in acts(&adm, GalaxyId::new()).await {
        assert_eq!(error.code, ErrorCode::GalaxyNotFound, "{error}");
    }
}

/// A dashboard token whose person holds server power and has not signed in
/// lately changes nothing, and learns nothing.
#[tokio::test]
async fn a_dashboard_token_needs_a_fresh_sign_in() {
    let w = world().await;
    let auth = &w.hub.auth;
    // An administrator who is also an owner, by a role of the galaxy.
    w.member(w.analytics, user(&w.adm), Some("owner")).await;
    let (_, issued) = token_for(&w.hub, "adm").await;
    let stale = auth
        .authenticate_bearer(&issued.value, Some(addr("192.0.2.1")))
        .await
        .unwrap();
    w.hub.clock.advance(crate::dashboard::FRESH_SIGN_IN + 1);
    for id in [w.analytics, GalaxyId::new()] {
        let who = user(&w.plain);
        for answer in [
            auth.edit_galaxy(&stale, id, 1, None, None)
                .await
                .map(|_| ()),
            auth.delete_galaxy(&stale, id, 1).await,
            auth.put_galaxy_member(&stale, id, who, "owner", 0)
                .await
                .map(|_| ()),
            auth.remove_galaxy_member(&stale, id, who, 1).await,
        ] {
            assert_eq!(code(answer), Err(ErrorCode::AuthRecentSigninRequired));
        }
    }
    assert_eq!(w.role_in(w.analytics, user(&w.plain)).await, None);
}

#[tokio::test]
async fn a_member_is_changed_on_the_revision_that_was_read() {
    let w = world().await;
    let auth = &w.hub.auth;
    let g = w.analytics;
    let gown = w.hub.principal(&w.gown).await;
    let conflict = invalid_answer(ErrorCode::ConflictRevision);
    let gmem = user(&w.gmem);
    let seat = w.seat(g, gmem).await.unwrap();
    for (expected, says) in [(0, "already"), (seat.revision + 1, "since you read it")] {
        let put = auth.put_galaxy_member(&gown, g, gmem, "admin", expected);
        let error = conflict(put.await.unwrap_err());
        assert!(error.message.contains(says), "{error}");
    }
    let removed = auth.remove_galaxy_member(&gown, g, gmem, seat.revision + 1);
    conflict(removed.await.unwrap_err());
    let put = auth.put_galaxy_member(&gown, g, user(&w.plain), "member", 4);
    let error = conflict(put.await.unwrap_err());
    assert!(error.message.contains("no longer"), "{error}");
    let error = w.remove(&gown, g, user(&w.plain)).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RequestNotFound);
    assert!(error.message.contains("is not a member"), "{error}");
    // The same role again changes nothing and is no event.
    assert_eq!(w.put(&gown, g, gmem, "member").await.unwrap(), seat);
    assert_eq!(w.seat(g, gmem).await.unwrap(), seat);
    assert_eq!(w.hub.events.count("galaxy.member_changed"), 0);
    // What does not exist is named.
    let nobody = RulePrincipal::User(UserId::new());
    let error = w.put(&gown, g, nobody, "member").await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RequestNotFound);
    let error = w.put(&gown, g, user(&w.plain), "gone").await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RoleNotFound);
}

/// What another request changed between the checks and the write is said for
/// what it is: the store answers the same for each.
#[tokio::test]
async fn what_changed_before_the_write_is_told_apart() {
    let w = world().await;
    let g = w.finance;
    w.member(g, user(&w.gown), Some("owner")).await;
    let adm = w.hub.principal(&w.adm).await;
    let short = galaxy_role("short", &["galaxy.open"], None);
    w.hub.auth.create_galaxy_role(&adm, short).await.unwrap();
    let gown = w.hub.principal(&w.gown).await;
    let (auth, store) = w.hub.faulty().await;
    const PUT: &str = "put_galaxy_member";
    let who = user(&w.plain);
    for (what, role, want) in [
        ("member", "short", ErrorCode::ConflictRevision),
        ("role changed", "short", ErrorCode::ConflictRevision),
        ("role", "short", ErrorCode::RoleNotFound),
        ("galaxy", "member", ErrorCode::GalaxyNotFound),
    ] {
        store.hold(PUT, 1);
        let put = auth.put_galaxy_member(&gown, g, who, role, 0);
        let meanwhile = async {
            while store.held(PUT) == 0 {
                tokio::task::yield_now().await;
            }
            match what {
                "member" => w.member(g, who, Some("member")).await,
                "role changed" => {
                    let change = GalaxyRoleChange {
                        description: Some("d".to_owned()),
                        ..GalaxyRoleChange::default()
                    };
                    w.change_role(&adm, "short", change).await.unwrap();
                }
                "role" => {
                    let gone = w
                        .hub
                        .auth
                        .delete_role(&adm, RoleKind::Galaxy, "short", None, None);
                    gone.await.unwrap();
                }
                _ => {
                    let row = w.galaxy(g).await;
                    w.hub
                        .auth
                        .delete_galaxy(&adm, g, row.revision)
                        .await
                        .unwrap();
                }
            }
            store.let_go(PUT);
        };
        let (answer, ()) = tokio::join!(put, meanwhile);
        let error = answer.unwrap_err();
        assert_eq!(error.code, want, "{what}: {error}");
        if what == "member" {
            assert!(error.message.contains("already"), "{error}");
            w.member(g, who, None).await;
        }
    }
}

/// `put` compares the check that writes nothing with the act: both say that
/// the galaxy is full.
#[tokio::test]
async fn a_full_galaxy_is_said_before_the_act() {
    let w = world().await;
    let gown = w.hub.principal(&w.gown).await;
    let g = w.analytics;
    let made = w.put(&gown, g, user(&w.plain), "member").await.unwrap();
    let plain = w.remove(&gown, g, user(&w.plain)).await;
    plain.unwrap();
    let store = &w.hub.store;
    let role = store.role(RoleKind::Galaxy, "member").await.unwrap();
    let revision = role.unwrap().revision;
    let full = openseat_types::galaxies::MAX_GALAXY_MEMBERS as usize;
    for i in store.galaxy_members(g).await.unwrap().len()..full {
        let group = w.hub.group(&format!("group-{i}"), &[]).await;
        let member = GalaxyMember {
            id: openseat_types::id::GalaxyMemberId::new(),
            principal: RulePrincipal::Group(group.id),
            ..made.clone()
        };
        store.put_galaxy_member(&member, 0, revision).await.unwrap();
    }
    let one_more = w.put(&gown, g, user(&w.plain), "member").await;
    assert_eq!(code(one_more), Err(ErrorCode::GalaxyAtLimit));
}

#[tokio::test]
async fn the_texts_and_the_bounds_of_a_galaxy() {
    let w = world().await;
    let auth = &w.hub.auth;
    let g = w.analytics;
    let gadm = w.hub.principal(&w.gadm).await;
    let was = w.galaxy(g).await;
    let title = |t: &str| Some(t.to_owned());
    let stale = auth.edit_galaxy(&gadm, g, was.revision + 1, title("A"), None);
    assert_eq!(code(stale.await), Err(ErrorCode::ConflictRevision));
    let long = auth.edit_galaxy(&gadm, g, was.revision, title(&"x".repeat(101)), None);
    assert_eq!(code(long.await), Err(ErrorCode::RequestInvalid));
    assert_eq!(w.galaxy(g).await, was);
    let edited = auth
        .edit_galaxy(&gadm, g, was.revision, title("Analytics"), None)
        .await
        .unwrap();
    assert_eq!(edited, w.galaxy(g).await);
    assert_eq!(
        (edited.title.as_str(), &edited.description),
        ("Analytics", &was.description)
    );

    // The bounds are the server's: no owner sets them, a manager of galaxies
    // does.
    let bounds = PutBounds {
        max_spaces: Some(0),
        ..PutBounds::default()
    };
    let gown = w.hub.principal(&w.gown).await;
    let own = auth.set_galaxy_bounds(&gown, g, edited.revision, bounds);
    assert_eq!(code(own.await), Err(ErrorCode::AuthForbidden));
    let adm = w.hub.principal(&w.adm).await;
    let keeper = role_of(
        RoleKind::Server,
        "keeper",
        &["server.galaxies.manage"],
        Some("viewer"),
    );
    let keeper = auth.create_role(&adm, keeper).await.unwrap();
    let keeper = ServerRole::parse(&keeper.key).unwrap();
    let keeper = w.hub.user("keeper", keeper).await;
    let keeper = w.hub.principal(&keeper).await;
    let many = PutBounds {
        max_volumes: Some(101),
        ..PutBounds::default()
    };
    let many = auth.set_galaxy_bounds(&keeper, g, edited.revision, many);
    assert_eq!(code(many.await), Err(ErrorCode::RequestInvalid));
    let stale = auth.set_galaxy_bounds(&keeper, g, was.revision, bounds);
    assert_eq!(code(stale.await), Err(ErrorCode::ConflictRevision));
    // Below what the galaxy has is allowed.
    let set = auth
        .set_galaxy_bounds(&keeper, g, edited.revision, bounds)
        .await
        .unwrap();
    assert_eq!(set.bounds.max_spaces, 0);
    assert_eq!(set.bounds.max_volumes, was.bounds.max_volumes);
    assert_eq!(set, w.galaxy(g).await);
    // Who sets the bounds changes neither texts nor members.
    let edit = auth.edit_galaxy(&keeper, g, set.revision, title("B"), None);
    assert_eq!(code(edit.await), Err(ErrorCode::AuthForbidden));
    assert_eq!(
        code(w.put(&keeper, g, user(&w.plain), "member").await),
        Err(ErrorCode::AuthForbidden)
    );
    let updated = w.hub.events.details("galaxy.updated");
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0]["galaxy_id"], g.to_string());
    let changed = w.hub.events.details("galaxy.bounds_changed");
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0]["galaxy_id"], g.to_string());
    assert_eq!(changed[0]["new"]["max_spaces"], 0);
}

#[tokio::test]
async fn a_galaxy_with_a_space_is_not_deleted() {
    let w = world().await;
    let auth = &w.hub.auth;
    w.member(w.finance, user(&w.gown), Some("owner")).await;
    w.member(w.finance, user(&w.gadm), Some("admin")).await;
    let gown = w.hub.principal(&w.gown).await;
    let gadm = w.hub.principal(&w.gadm).await;
    let full = w.galaxy(w.analytics).await;
    let error = auth
        .delete_galaxy(&gown, full.id, full.revision)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::GalaxyNotEmpty);
    assert!(error.message.contains("1 space and 0 volumes"), "{error}");
    let empty = w.galaxy(w.finance).await;
    let by_admin = auth.delete_galaxy(&gadm, empty.id, empty.revision).await;
    assert_eq!(code(by_admin), Err(ErrorCode::AuthForbidden));
    let stale = auth
        .delete_galaxy(&gown, empty.id, empty.revision + 1)
        .await;
    assert_eq!(code(stale), Err(ErrorCode::ConflictRevision));

    // A space that comes after the count: the store refuses.
    let (raced, store) = w.hub.faulty().await;
    store.hold("delete_galaxy", 1);
    let delete = raced.delete_galaxy(&gown, empty.id, empty.revision);
    let meanwhile = async {
        while store.held("delete_galaxy") == 0 {
            tokio::task::yield_now().await;
        }
        testing_galaxies::give_to_galaxy(&w.hub.store, w.ingest.id, empty.id)
            .await
            .unwrap();
        store.let_go("delete_galaxy");
    };
    let (answer, ()) = tokio::join!(delete, meanwhile);
    assert_eq!(code(answer), Err(ErrorCode::GalaxyNotEmpty));
    assert_eq!(w.hub.events.count("galaxy.deleted"), 0);

    auth.delete_galaxy(&gown, full.id, full.revision)
        .await
        .unwrap();
    assert!(w.hub.store.galaxy(full.id).await.unwrap().is_none());
    assert!(w.holds(&w.gmem, full.id).await.is_empty());
    let details = w.hub.events.details("galaxy.deleted");
    assert_eq!(details.len(), 1);
    assert_eq!(details[0]["galaxy_id"], full.id.to_string());
}

#[tokio::test]
async fn a_narrow_token_gives_no_galaxy_role() {
    let w = world().await;
    let gown = w.hub.principal(&w.gown).await;
    let g = w.analytics;
    let who = user(&w.plain);
    for scope in ["deploy:sales", "read", "space-role:owner"] {
        let token = scoped(&gown, &[scope]);
        let error = w.put(&token, g, who, "member").await.unwrap_err();
        assert_eq!(error.code, ErrorCode::AuthForbidden, "{scope}: {error}");
        let error = w.remove(&token, g, user(&w.gmem)).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::AuthForbidden, "{scope}: {error}");
    }
    assert_eq!(w.role_in(g, who).await, None);
    w.put(&scoped(&gown, &["deploy"]), g, who, "admin")
        .await
        .unwrap();
}

/// A node that has galaxies turned off looks for galaxies when it is active,
/// and never again: none is made beside it (GX-78). One that is refused for
/// the difference stays joining, and changes nothing here.
#[tokio::test]
async fn a_node_without_galaxies_stops_new_galaxies() {
    use openseat_store::repo::MemberRepo;
    let w = world().await;
    let adm = w.hub.principal(&w.adm).await;
    let node = w
        .hub
        .member_with(
            openseat_types::release::GALAXIES_SERIAL,
            &["galaxies.enabled"],
        )
        .await;
    let auth = &w.hub.auth;
    auth.create_galaxy(&adm, named("research")).await.unwrap();
    w.hub.store.activate_member(&node).await.unwrap();
    let error = auth.create_galaxy(&adm, named("sales")).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::GalaxyClusterMixed);
    assert!(error.message.contains("`galaxies.enabled`"), "{error}");
    assert_eq!(w.hub.store.list_galaxies().await.unwrap().len(), 3);
    w.hub.store.leave_member(&node, false).await.unwrap();
    auth.create_galaxy(&adm, named("sales")).await.unwrap();
}

#[tokio::test]
async fn an_older_node_stops_new_galaxies() {
    let w = world().await;
    let auth = &w.hub.auth;
    let adm = w.hub.principal(&w.adm).await;
    let maker = role_of(
        RoleKind::Server,
        "maker",
        &["server.galaxies.create"],
        Some("viewer"),
    );
    let maker = auth.create_role(&adm, maker).await.unwrap();
    let maker = ServerRole::parse(&maker.key).unwrap();
    let maker = w.hub.user("maker", maker).await;
    let maker = w.hub.principal(&maker).await;
    w.hub.member_of_release(1).await;
    let error = auth
        .create_galaxy(&adm, named("research"))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::GalaxyClusterMixed);
    assert!(error.message.contains("old-node"), "{error}");
    // The name of a node is for who reads the state of the server.
    let error = auth
        .create_galaxy(&maker, named("research"))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::GalaxyClusterMixed);
    assert!(!error.message.contains("old-node"), "{error}");
    assert_eq!(w.hub.store.list_galaxies().await.unwrap().len(), 2);

    // What such a node cannot read is not written either: a galaxy role, and
    // the permissions of galaxies in a role or a token.
    let mixed = Err(ErrorCode::RoleClusterMixed);
    let opener = galaxy_role("opener", &["galaxy.open"], None);
    assert_eq!(code(auth.create_galaxy_role(&adm, opener).await), mixed);
    let change = GalaxyRoleChange {
        description: Some("d".to_owned()),
        ..GalaxyRoleChange::default()
    };
    assert_eq!(code(w.change_role(&adm, "member", change).await), mixed);
    for perm in ["server.galaxies.create", "server.galaxies.manage"] {
        let role = role_of(RoleKind::Server, "other", &[perm], Some("viewer"));
        assert_eq!(code(auth.create_role(&adm, role).await), mixed, "{perm}");
        let token = NewToken {
            label: "t".to_owned(),
            scopes: vec![ScopeEntry::parse_stored(perm).unwrap()],
            expires_at: None,
            user: None,
        };
        let error = auth.create_token(&adm, token).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::RoleClusterMixed, "{perm}: {error}");
        assert!(error.message.contains(perm), "{error}");
    }
    // Members go on: the older node reads none of it.
    w.put(&adm, w.analytics, user(&w.plain), "member")
        .await
        .unwrap();
}

#[tokio::test]
async fn widening_a_galaxy_role_needs_admin() {
    let w = world().await;
    let auth = &w.hub.auth;
    let adm = w.hub.principal(&w.adm).await;
    // It covers every act on a role, all of the spaces and of the galaxies.
    let narrow = scoped(&adm, &["server.roles.manage", "deploy"]);
    let plain = w.hub.principal(&w.plain).await;
    let opens = ["galaxy.open"];
    let manages = ["galaxy.open", "galaxy.members.manage"];
    let not_held = Err(ErrorCode::RoleNotHeld);
    let make = async |actor: &Principal, new| code(auth.create_galaxy_role(actor, new).await);
    let permissions = |all: &[&str]| GalaxyRoleChange {
        permissions: Some(texts(all)),
        ..GalaxyRoleChange::default()
    };
    let space = |role: Option<&str>| GalaxyRoleChange {
        space_role: Some(role.map(str::to_owned)),
        ..GalaxyRoleChange::default()
    };

    let opener = || galaxy_role("opener", &opens, None);
    assert_eq!(make(&plain, opener()).await, Err(ErrorCode::AuthForbidden));
    // Its own shape: it opens the galaxy, names a space role that exists, and
    // holds permissions of galaxies.
    let invalid = Err(ErrorCode::RoleInvalid);
    let shut = galaxy_role("shut", &["galaxy.members.manage"], None);
    assert_eq!(make(&adm, shut).await, invalid);
    let other_kind = galaxy_role("other", &["galaxy.open", "space.open"], None);
    assert!(make(&adm, other_kind).await.is_err());
    let lost = galaxy_role("lost", &opens, Some("no-such"));
    assert_eq!(make(&adm, lost).await, Err(ErrorCode::RoleNotFound));
    let member = galaxy_role("m", &manages, None);
    assert_eq!(make(&narrow, member).await, not_held);
    let reads = galaxy_role("r", &opens, Some("viewer"));
    assert_eq!(make(&narrow, reads).await, not_held);
    assert_eq!(make(&narrow, opener()).await, Ok(()));
    let taken = make(&narrow, opener()).await;
    assert_eq!(taken, Err(ErrorCode::ConflictNameTaken));
    assert_eq!(
        w.change_role(&narrow, "opener", permissions(&manages))
            .await
            .map_err(|e| e.code),
        not_held
    );
    assert_eq!(
        code(
            w.change_role(&narrow, "opener", space(Some("viewer")))
                .await
        ),
        not_held
    );

    let full = galaxy_role("full", &manages, Some("collaborator"));
    assert_eq!(make(&adm, full).await, Ok(()));
    // A smaller space role beside a permission that changes something is
    // covered by more reaches: it widens the role.
    assert_eq!(
        code(w.change_role(&narrow, "full", space(Some("viewer"))).await),
        not_held
    );
    assert_eq!(
        code(w.change_role(&narrow, "full", space(None)).await),
        not_held
    );
    // Taking away is a narrowing, and so is a smaller space role once
    // nothing else waits for the reach.
    assert_eq!(
        code(
            w.change_role(&narrow, "full", permissions(&["galaxy.members.manage"]))
                .await
        ),
        invalid
    );
    assert_eq!(
        code(w.change_role(&narrow, "full", permissions(&opens)).await),
        Ok(())
    );
    assert_eq!(
        code(w.change_role(&narrow, "full", space(None)).await),
        Ok(())
    );
    // The change counts at once.
    assert!(auth.roles().unwrap().galaxy("owner").is_some());
    let row = w
        .hub
        .store
        .role_by_name(RoleKind::Galaxy, "full")
        .await
        .unwrap()
        .unwrap();
    assert!(
        auth.roles()
            .unwrap()
            .galaxy(&row.key)
            .unwrap()
            .space_perms
            .is_empty()
    );

    // The one that administrators are held to is locked, a seeded one keeps
    // its name, and a stale revision writes nothing.
    let rename = GalaxyRoleChange {
        name: Some("people".to_owned()),
        ..GalaxyRoleChange::default()
    };
    assert_eq!(
        code(w.change_role(&adm, "member", rename.clone()).await),
        Err(ErrorCode::RoleSeeded)
    );
    let stale = auth.update_galaxy_role(&adm, "full", None, row.revision + 1, rename.clone());
    assert_eq!(code(stale.await), Err(ErrorCode::ConflictRevision));
    let other = auth.update_galaxy_role(&adm, "full", Some("other"), row.revision, rename.clone());
    assert_eq!(code(other.await), Err(ErrorCode::ConflictRevision));
    w.change_role(&narrow, "full", rename).await.unwrap();
    let made = w.hub.events.details("role.created");
    let full = made.iter().find(|d| d["name"] == "full").unwrap();
    assert_eq!(
        (&full["kind"], &full["space_role"]),
        (&"galaxy".into(), &"collaborator".into())
    );
    let updated = w.hub.events.details("role.updated");
    assert_eq!(updated[1]["space_role"]["old"], "collaborator");
    assert!(updated[1]["space_role"]["new"].is_null());
}

/// A galaxy role goes with its members moved to another, which is an edit
/// for each of them.
#[tokio::test]
async fn a_galaxy_role_is_deleted_with_its_members_moved() {
    let w = world().await;
    let auth = &w.hub.auth;
    let g = w.analytics;
    let adm = w.hub.principal(&w.adm).await;
    let narrow = scoped(&adm, &["server.roles.manage", "deploy"]);
    for name in ["old", "same", "more"] {
        let space = (name == "more").then_some("viewer");
        let new = galaxy_role(name, &["galaxy.open"], space);
        auth.create_galaxy_role(&adm, new).await.unwrap();
    }
    for galaxy in [g, w.finance] {
        w.put(&adm, galaxy, user(&w.plain), "old").await.unwrap();
    }
    let delete = async |actor: &Principal, name: &str, to: Option<&str>| {
        auth.delete_role(actor, RoleKind::Galaxy, name, None, to)
            .await
    };
    let error = delete(&narrow, "old", None).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RoleInUse);
    assert!(error.message.contains("2 members of 2 galaxies"), "{error}");
    // The page of a review asks without deleting.
    let asked = auth
        .check_role_delete(&narrow, RoleKind::Galaxy, "old", None)
        .await;
    assert_eq!(code(asked), Err(ErrorCode::RoleInUse));
    let wider = delete(&narrow, "old", Some("more")).await;
    assert_eq!(code(wider), Err(ErrorCode::RoleNotHeld));
    let before = w.holds(&w.plain, g).await;
    assert!(!before.is_empty());
    let moved = delete(&narrow, "old", Some("same")).await.unwrap();
    assert_eq!(moved.members, 2);
    let deleted = w.hub.events.details("role.deleted");
    assert_eq!(deleted[0]["moved"], serde_json::json!({ "members": 2 }));
    let same = w
        .hub
        .store
        .role_by_name(RoleKind::Galaxy, "same")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(w.role_in(g, user(&w.plain)).await.unwrap(), same.key);
    // The account is read again: it still opens the galaxy.
    assert_eq!(w.holds(&w.plain, g).await, before);
    // A role nobody holds goes, whatever is named in its place.
    delete(&narrow, "more", None).await.unwrap();
    // A space role that a galaxy role names stays.
    let reader = role_of(RoleKind::Space, "reader", &["space.open"], None);
    auth.create_role(&adm, reader).await.unwrap();
    let new = galaxy_role("readers", &["galaxy.open"], Some("reader"));
    auth.create_galaxy_role(&adm, new).await.unwrap();
    let gone = auth
        .delete_role(&adm, RoleKind::Space, "reader", None, Some("viewer"))
        .await;
    assert_eq!(code(gone), Err(ErrorCode::RoleInUse));
}

/// What a member of a galaxy may change waits until the server role reaches
/// the space role (GX-14). Making the reach wider switches it on: the
/// credential covers it, or is refused.
#[tokio::test]
async fn a_wider_reach_wakes_nothing_the_token_does_not_cover() {
    let w = world().await;
    let auth = &w.hub.auth;
    let g = w.analytics;
    let vwr = w.hub.user("vwr", ServerRole::Viewer).await;
    let other = w.hub.user("other", ServerRole::Viewer).await;
    w.member(g, user(&vwr), Some("admin")).await;
    let adm = w.hub.principal(&w.adm).await;
    // Everything but what changes a galaxy: `read` covers the rest of one.
    let scopes = [
        "read",
        "space-role:owner",
        "server.spaces.create",
        "server.users.manage",
        "server.groups.manage",
        "server.roles.manage",
    ];
    let reads = scoped(&adm, &scopes);
    let refused = |answer: Result<()>| {
        let error = invalid_answer(ErrorCode::RoleNotHeld)(answer.unwrap_err());
        assert!(error.message.contains("A wider reach"), "{error}");
        assert!(error.message.contains("galaxy."), "{error}");
        assert!(!error.message.contains("analytics"), "{error}");
    };
    // By a role of the account.
    let give = w.set_role(&reads, &vwr, ServerRole::Publisher).await;
    refused(give.map(|_| ()));
    assert_eq!(w.row(&vwr).await.role, ServerRole::Viewer);
    w.set_role(&reads, &other, ServerRole::Publisher)
        .await
        .unwrap();
    // By a role of a group it is in.
    let team = w.hub.group("team", &[&vwr]).await;
    let set = async |actor: &Principal, role: Option<&str>| {
        let row = w.hub.store.group(team.id).await.unwrap().unwrap();
        auth.set_group_role(actor, row.id, row.revision, role)
            .await
            .map(|_| ())
    };
    refused(set(&reads, Some("publisher")).await);
    // By joining a group that has one.
    w.set_members(&adm, &team, &[]).await.unwrap();
    set(&reads, Some("publisher")).await.unwrap();
    refused(w.set_members(&reads, &team, &[vwr.id]).await);
    w.set_members(&reads, &team, &[other.id]).await.unwrap();

    // By an edit of the reach of a role, or of the space role it is: who
    // holds it is not asked.
    let small = role_of(RoleKind::Space, "small", &["space.open"], None);
    auth.create_role(&adm, small).await.unwrap();
    for (name, reach) in [("low", "small"), ("high", "owner")] {
        let role = role_of(RoleKind::Server, name, &[], Some(reach));
        auth.create_role(&adm, role).await.unwrap();
    }
    let reach = |to: &str| RoleChange {
        reach: Some(to.to_owned()),
        ..RoleChange::default()
    };
    let server = RoleKind::Server;
    refused(
        w.change_space_or_server_role(&reads, server, "low", reach("owner"))
            .await,
    );
    let wider = RoleChange {
        permissions: Some(texts(&["space.open", "space.logs.read"])),
        ..RoleChange::default()
    };
    let space = RoleKind::Space;
    refused(
        w.change_space_or_server_role(&reads, space, "small", wider.clone())
            .await,
    );
    // By a replacement of a role that is held.
    let low = w
        .hub
        .store
        .role_by_name(server, "low")
        .await
        .unwrap()
        .unwrap();
    // A sign-in reads the roles that were made since.
    let adm = w.hub.principal(&w.adm).await;
    let reads = scoped(&adm, &scopes);
    w.set_role(&adm, &vwr, ServerRole::parse(&low.key).unwrap())
        .await
        .unwrap();
    let moved = auth
        .delete_role(&reads, server, "low", None, Some("high"))
        .await;
    refused(moved.map(|_| ()));

    // The one who covers it does all of these.
    let all = &adm;
    w.change_space_or_server_role(all, space, "small", wider)
        .await
        .unwrap();
    // A smaller reach wakes nothing.
    w.change_space_or_server_role(&reads, server, "high", reach("viewer"))
        .await
        .unwrap();
    w.change_space_or_server_role(all, server, "high", reach("owner"))
        .await
        .unwrap();
    auth.delete_role(all, server, "low", None, Some("high"))
        .await
        .unwrap();
}

/// A smaller space role is covered by more reaches: where a galaxy role
/// waits for one, and for `collaborator`, only an administrator makes it so.
#[tokio::test]
async fn a_smaller_space_role_of_a_galaxy_role_needs_admin() {
    let w = world().await;
    let auth = &w.hub.auth;
    let adm = w.hub.principal(&w.adm).await;
    let narrow = scoped(&adm, &["server.roles.manage", "deploy"]);
    let wide = ["space.open", "space.logs.read"];
    for name in ["waits", "reads", "free"] {
        let new = role_of(RoleKind::Space, name, &wide, None);
        auth.create_role(&adm, new).await.unwrap();
    }
    let manages = ["galaxy.open", "galaxy.members.manage"];
    for (name, permissions, space) in [("a", &manages[..], "waits"), ("b", &manages[..1], "reads")]
    {
        let new = galaxy_role(name, permissions, Some(space));
        auth.create_galaxy_role(&adm, new).await.unwrap();
    }
    let smaller = || RoleChange {
        permissions: Some(texts(&wide[..1])),
        ..RoleChange::default()
    };
    let space = RoleKind::Space;
    for (name, want) in [
        ("waits", Err(ErrorCode::RoleNotHeld)),
        ("collaborator", Err(ErrorCode::RoleNotHeld)),
        ("reads", Ok(())),
        ("free", Ok(())),
    ] {
        let answer = w
            .change_space_or_server_role(&narrow, space, name, smaller())
            .await;
        assert_eq!(code(answer), want, "{name}");
    }
    for name in ["waits", "collaborator"] {
        w.change_space_or_server_role(&adm, space, name, smaller())
            .await
            .unwrap();
    }
}

/// A rule that counts only for the members of the galaxy starts to count
/// when its account becomes one (GX-16): who makes it one holds the rule's
/// role in that space.
#[tokio::test]
async fn becoming_a_member_wakes_no_rule_the_actor_does_not_hold() {
    let w = world().await;
    let auth = &w.hub.auth;
    let g = w.analytics;
    let adm = w.hub.principal(&w.adm).await;
    // Manages members and holds nothing in the spaces.
    let door = ["galaxy.open", "galaxy.members.manage"];
    auth.create_galaxy_role(&adm, galaxy_role("door", &door, None))
        .await
        .unwrap();
    let opener = galaxy_role("opener", &door[..1], None);
    auth.create_galaxy_role(&adm, opener).await.unwrap();
    w.put(&adm, g, user(&w.mgr), "door").await.unwrap();
    // `account-manager` holds nothing in a space.
    let mgr = w.hub.principal(&w.mgr).await;
    let board = w.hub.space("board", &w.adm, Visibility::Private).await;
    // The rules of a galaxy's space are written by raw SQL until its
    // access is an act.
    let bound = async |space: &openseat_store::model::Space, who| {
        testing_galaxies::write_owners(&w.hub.store, space.id, Some(w.adm.id), None)
            .await
            .unwrap();
        w.hub.grant(space, who, SpaceRole::Collaborator).await;
        testing_galaxies::bind_rule(&w.hub.store, space.id, who)
            .await
            .unwrap();
        if space.id == w.ingest.id {
            testing_galaxies::give_to_galaxy(&w.hub.store, space.id, g)
                .await
                .unwrap();
        }
    };
    bound(&w.ingest, user(&w.plain)).await;
    let crew = w.hub.group("crew", &[&w.gmem]).await;
    let one = w.hub.user("one", ServerRole::Publisher).await;
    let team = w.hub.group("team", &[&one]).await;
    bound(&w.ingest, RulePrincipal::Group(team.id)).await;
    let refused = |answer: Result<()>| {
        let error = invalid_answer(ErrorCode::RoleNotHeld)(answer.unwrap_err());
        assert!(error.message.contains("only for its members"), "{error}");
        assert!(!error.message.contains("ingest"), "{error}");
        assert!(!error.message.contains("analytics"), "{error}");
    };
    let put = async |actor: &Principal, who| w.put(actor, g, who, "opener").await.map(|_| ());
    // The rule names the account, a group of it, the group that joins.
    refused(put(&mgr, user(&w.plain)).await);
    refused(put(&mgr, user(&one)).await);
    refused(put(&mgr, RulePrincipal::Group(team.id)).await);
    assert_eq!(w.role_in(g, user(&w.plain)).await, None);
    // By joining a group that is a member.
    put(&mgr, RulePrincipal::Group(crew.id)).await.unwrap();
    refused(w.set_members(&mgr, &crew, &[w.gmem.id, w.plain.id]).await);
    assert_eq!(w.members(crew.id).await, [w.gmem.id]);
    // One that no rule names, and one that is a member already.
    let two = w.hub.user("two", ServerRole::Publisher).await;
    put(&mgr, user(&two)).await.unwrap();
    bound(&w.ingest, user(&two)).await;
    let door_too = w.put(&mgr, g, user(&two), "door").await;
    door_too.unwrap();
    // A rule that is not bound counts already.
    let four = w.hub.user("four", ServerRole::Publisher).await;
    testing_galaxies::write_owners(&w.hub.store, w.ingest.id, Some(w.adm.id), None)
        .await
        .unwrap();
    w.hub
        .grant(&w.ingest, user(&four), SpaceRole::Collaborator)
        .await;
    testing_galaxies::give_to_galaxy(&w.hub.store, w.ingest.id, g)
        .await
        .unwrap();
    put(&mgr, user(&four)).await.unwrap();
    // A rule of a space outside the galaxy does not wait for it.
    let three = w.hub.user("three", ServerRole::Publisher).await;
    bound(&board, user(&three)).await;
    put(&mgr, user(&three)).await.unwrap();
    // Who holds the rule's role in the space.
    let gadm = w.hub.principal(&w.gadm).await;
    put(&gadm, user(&one)).await.unwrap();
    w.set_members(&adm, &crew, &[w.gmem.id, w.plain.id])
        .await
        .unwrap();
}

/// GX-15: an account manager disables or deletes the last owner; the galaxies
/// without one are recorded, and named to who may open them.
#[tokio::test]
async fn a_galaxy_that_loses_its_last_owner_is_named() {
    let w = world().await;
    let auth = &w.hub.auth;
    let mgr = w.hub.principal(&w.mgr).await;
    // `finance` has never had an owner: it is not this act that took one.
    let row = w.row(&w.gown).await;
    let reset = auth.reset_password(&mgr, row.id, row.revision).await;
    assert_eq!(code(reset), Err(ErrorCode::RoleTargetExceeds));
    let change = |disabled| UserChange {
        disabled: Some(disabled),
        ..UserChange::default()
    };
    let (off, left) = auth
        .update_user_and_note(&mgr, row.id, row.revision, change(true))
        .await
        .unwrap();
    assert!(off.disabled);
    // The manager may not open the galaxy: it is counted, not named.
    let told = |left: &Ownerless| {
        let named: Vec<_> = left.named.iter().map(|(id, _)| *id).collect();
        (named, left.others)
    };
    assert_eq!(told(&left), (vec![], 1));
    // Disabling again takes nothing more.
    let again = auth
        .update_user_and_note(&mgr, off.id, off.revision, change(true))
        .await
        .unwrap();
    assert_eq!(again.1, Ownerless::default());
    // Not the last owner: nothing to say.
    let adm = w.hub.principal(&w.adm).await;
    for user_ in [&w.gadm, &w.gmem] {
        w.put(&adm, w.analytics, user(user_), "owner")
            .await
            .unwrap();
    }
    let row = w.row(&w.gadm).await;
    let left = auth
        .delete_user_and_note(&adm, row.id, row.revision)
        .await
        .unwrap();
    assert_eq!(left, Ownerless::default());
    let row = w.row(&w.gmem).await;
    let left = auth
        .delete_user_and_note(&adm, row.id, row.revision)
        .await
        .unwrap();
    assert_eq!(told(&left), (vec![w.analytics], 0));
    // What the token does not cover is not named either.
    let one = w.hub.user("one", ServerRole::Publisher).await;
    for galaxy in [w.analytics, w.finance] {
        w.put(&adm, galaxy, user(&one), "owner").await.unwrap();
    }
    let narrow = scoped(
        &adm,
        &[
            "server.users.manage",
            "server.spaces.create",
            "space-role:owner",
        ],
    );
    let row = w.row(&one).await;
    let left = auth
        .delete_user_and_note(&narrow, row.id, row.revision)
        .await
        .unwrap();
    assert_eq!(told(&left), (vec![], 2));
    // The events name each.
    let details = w.hub.events.details("galaxy.ownerless");
    assert_eq!(details.len(), 4);
    assert_eq!(details[3]["galaxy"], "finance");
    assert_eq!(details[0]["galaxy"], "analytics");
    assert_eq!(details[0]["galaxy_id"], w.analytics.to_string());
    assert_eq!(
        (&details[0]["user"], &details[1]["user"]),
        (&"gown".into(), &"gmem".into())
    );
}

/// The role that is checked is the role that is written: a node that has not
/// read an edit of it yet gives nobody the new one.
#[tokio::test]
async fn a_role_edited_on_another_node_is_not_given_unread() {
    let w = world().await;
    let g = w.analytics;
    let adm = w.hub.principal(&w.adm).await;
    let opener = galaxy_role("opener", &["galaxy.open"], None);
    w.hub.auth.create_galaxy_role(&adm, opener).await.unwrap();
    let gadm = w.hub.principal(&w.gadm).await;
    let second = w.hub.second_member().await;
    let there = second.principal(&w.adm).await;
    let row = w
        .hub
        .store
        .role_by_name(RoleKind::Galaxy, "opener")
        .await
        .unwrap()
        .unwrap();
    let change = GalaxyRoleChange {
        permissions: Some(texts(&["galaxy.open", "galaxy.delete"])),
        ..GalaxyRoleChange::default()
    };
    second
        .auth
        .update_galaxy_role(&there, "opener", None, row.revision, change)
        .await
        .unwrap();
    let error = w.put(&gadm, g, user(&w.plain), "opener").await.unwrap_err();
    assert_eq!(error.code, ErrorCode::ConflictRevision, "{error}");
    assert_eq!(w.role_in(g, user(&w.plain)).await, None);
    w.hub.auth.load_roles().await.unwrap();
    let gadm = w.hub.principal(&w.gadm).await;
    let given = w.put(&gadm, g, user(&w.plain), "opener").await;
    assert_eq!(code(given), Err(ErrorCode::RoleNotHeld));
}

/// The default of the configuration is what the Hub's file says when it says
/// nothing.
#[tokio::test]
async fn the_galaxies_of_the_configuration_have_a_default() {
    let hub = hub().await;
    let adm = hub.user("adm", ServerRole::Admin).await;
    let adm = hub.principal(&adm).await;
    let made = hub
        .auth
        .create_galaxy(&adm, named("research"))
        .await
        .unwrap();
    let default = openseat_types::config::GalaxiesConfig::default().default_bounds;
    assert_eq!(made.bounds.max_spaces, default.max_spaces);
    assert_eq!(made.bounds.volume_quota, default.volume_quota.as_bytes());
}

/// Who becomes a member opens the spaces of the galaxy at the next request on
/// this node, and who was one does not.
#[tokio::test]
async fn a_change_of_a_member_counts_at_once() {
    let w = world().await;
    let auth = &w.hub.auth;
    let adm = w.hub.principal(&w.adm).await;
    let team = w.hub.group("team", &[&w.plain]).await;
    let two = w.hub.user("two", ServerRole::Publisher).await;
    let board = w.hub.space("board", &w.adm, Visibility::Private).await;
    let (ingest, board_at) = (w.hub.at(&w.ingest).await, w.hub.at(&board).await);
    let opens = async |user: &User, at| {
        let viewer = Viewer {
            user_id: user.id,
            name: user.name.clone(),
            groups: Vec::new(),
            credential: Credential::ContentSession {
                id: ContentSessionId::new(),
                scope: SessionScope::Address(at),
            },
            ends_at: None,
        };
        let answer = auth.inner.cache.may_open(Visitor::Viewer(&viewer), at);
        answer.await == AccessDecision::Allow
    };
    for who in [user(&w.plain), RulePrincipal::Group(team.id)] {
        assert!(!opens(&w.plain, ingest).await);
        w.put(&adm, w.analytics, who, "member").await.unwrap();
        assert!(opens(&w.plain, ingest).await);
        w.remove(&adm, w.analytics, who).await.unwrap();
        assert!(!opens(&w.plain, ingest).await);
    }
    // The first owner of a new galaxy, whose account was read before.
    assert!(!opens(&two, ingest).await);
    let new = NewGalaxy {
        owner: Some(two.id),
        ..named("research")
    };
    let made = auth.create_galaxy(&adm, new).await.unwrap();
    testing_galaxies::give_to_galaxy(&w.hub.store, board.id, made.id)
        .await
        .unwrap();
    assert!(opens(&two, board_at).await);
}

/// The sessions of a disabled account could not be ended: the account is
/// disabled, and a second try finds nothing left to say. So the events come
/// before the error.
#[tokio::test]
async fn an_ownerless_galaxy_is_recorded_when_the_sessions_stay() {
    let w = world().await;
    let adm = w.hub.principal(&w.adm).await;
    let (auth, store) = w.hub.faulty().await;
    store.arm("delete_sessions_of_user", 1);
    let row = w.row(&w.gown).await;
    let off = UserChange {
        disabled: Some(true),
        ..UserChange::default()
    };
    let answer = auth
        .update_user_and_note(&adm, row.id, row.revision, off)
        .await;
    assert!(answer.is_err());
    assert_eq!(store.fired("delete_sessions_of_user"), 1);
    assert!(w.row(&w.gown).await.disabled);
    let details = w.hub.events.details("galaxy.ownerless");
    assert_eq!(details.len(), 1);
    assert_eq!(details[0]["galaxy"], "analytics");
    assert_eq!(w.hub.events.count("user.updated"), 1);
}

/// A role that nobody held when it was checked is not handed over: who gets
/// it before the delete would hold a replacement that nobody checked.
#[tokio::test]
async fn a_role_given_during_its_delete_stays() {
    const DELETE: &str = "delete_role";
    let w = world().await;
    let adm = w.hub.principal(&w.adm).await;
    let hub = &w.hub.auth;
    let old = galaxy_role("old", &["galaxy.open"], None);
    let old = hub.create_galaxy_role(&adm, old).await.unwrap();
    let low = role_of(RoleKind::Server, "low", &[], Some("viewer"));
    let low = hub.create_role(&adm, low).await.unwrap();
    let small = role_of(RoleKind::Space, "small", &["space.open"], None);
    let small = hub.create_role(&adm, small).await.unwrap();
    let board = w.hub.space("board", &w.adm, Visibility::Private).await;
    // It may give none of the replacements.
    let adm = w.hub.principal(&w.adm).await;
    let narrow = scoped(&adm, &["server.roles.manage"]);
    let (auth, store) = w.hub.faulty().await;
    for (kind, name, to) in [
        (RoleKind::Galaxy, "old", "owner"),
        (RoleKind::Server, "low", "admin"),
        (RoleKind::Space, "small", "owner"),
    ] {
        store.hold(DELETE, 1);
        let delete = auth.delete_role(&narrow, kind, name, None, Some(to));
        let meanwhile = async {
            is_held(&store, DELETE).await;
            match kind {
                RoleKind::Galaxy => {
                    w.member(w.finance, user(&w.plain), Some(&old.key)).await;
                }
                RoleKind::Server => {
                    let role = ServerRole::parse(&low.key).unwrap();
                    w.set_role(&adm, &w.plain, role).await.unwrap();
                }
                RoleKind::Space => {
                    let role = SpaceRole::parse(&small.key).unwrap();
                    w.hub.grant(&board, user(&w.plain), role).await;
                }
            }
            store.let_go(DELETE);
        };
        let (answer, ()) = tokio::join!(delete, meanwhile);
        assert_eq!(code(answer), Err(ErrorCode::RoleInUse), "{name}");
    }
    let held = w.role_in(w.finance, user(&w.plain)).await;
    assert_eq!(held.unwrap(), old.key);
    assert_eq!(w.row(&w.plain).await.role.as_str(), low.key);
    let rules = w.hub.store.list_access_rules(board.id).await.unwrap();
    assert_eq!(rules[0].role.key().unwrap(), small.key);
    assert_eq!(w.hub.events.count("role.deleted"), 0);
}

/// The member that was checked is the member that is removed.
#[tokio::test]
async fn a_member_changed_during_the_removal_is_not_removed() {
    const REMOVE: &str = "delete_galaxy_member";
    let w = world().await;
    let g = w.analytics;
    let gadm = w.hub.principal(&w.gadm).await;
    let (auth, store) = w.hub.faulty().await;
    let who = user(&w.gmem);
    for (becomes, want) in [
        // `gadm` may remove a member, and no owner. `gown` is another.
        (Some("owner"), ErrorCode::ConflictRevision),
        (None, ErrorCode::RequestNotFound),
    ] {
        w.member(g, who, Some("member")).await;
        let expected = w.seat(g, who).await.unwrap().revision;
        store.hold(REMOVE, 1);
        let remove = auth.remove_galaxy_member(&gadm, g, who, expected);
        let meanwhile = async {
            is_held(&store, REMOVE).await;
            w.member(g, who, becomes).await;
            store.let_go(REMOVE);
        };
        let (answer, ()) = tokio::join!(remove, meanwhile);
        assert_eq!(code(answer), Err(want), "{becomes:?}");
        assert_eq!(w.role_in(g, who).await.as_deref(), becomes);
        assert_eq!(w.hub.events.count("galaxy.member_changed"), 0);
    }
}

/// A revision that is not the stored one ends the act before the write.
#[tokio::test]
async fn a_stale_member_does_not_reach_the_store() {
    const PUT: &str = "put_galaxy_member";
    let w = world().await;
    let g = w.analytics;
    let gown = w.hub.principal(&w.gown).await;
    let (auth, store) = w.hub.faulty().await;
    let who = user(&w.gmem);
    let revision = w.seat(g, who).await.unwrap().revision;
    store.hold(PUT, 1);
    let put = auth.put_galaxy_member(&gown, g, who, "admin", revision + 1);
    let answer = tokio::select! {
        answer = put => answer,
        () = is_held(&store, PUT) => panic!("the store was asked"),
    };
    assert_eq!(code(answer), Err(ErrorCode::ConflictRevision));
    assert_eq!((store.held(PUT), store.calls(PUT)), (0, 0));
}

// ------------------------------------------- spaces that a galaxy owns ----

impl World {
    /// An account with a role in `analytics`.
    async fn person(&self, name: &str, server: ServerRole, role: Option<&str>) -> User {
        let made = self.hub.user(name, server).await;
        if role.is_some() {
            self.member(self.analytics, user(&made), role).await;
        }
        made
    }

    /// A private space of `analytics` that this member made, as the act
    /// stores it: with a rule of the creator that is bound to the galaxy.
    async fn made_by(&self, name: &str, creator: &User) -> Space {
        let space = Space {
            id: SpaceId::new(),
            name: name.parse().unwrap(),
            revision: 1,
            ..self.ingest.clone()
        };
        let store = &self.hub.store;
        store
            .insert_space_in_galaxy(&space, creator.id)
            .await
            .unwrap();
        self.space_now(space.id).await
    }

    async fn space_now(&self, id: SpaceId) -> Space {
        self.hub.store.space(id).await.unwrap().unwrap()
    }

    async fn rules_of(&self, id: SpaceId) -> Vec<AccessRule> {
        self.hub.store.list_access_rules(id).await.unwrap()
    }

    /// Saves the access list on the revision stored now.
    async fn save(
        &self,
        actor: &Principal,
        id: SpaceId,
        visibility: Visibility,
        rules: &[(RulePrincipal, SpaceRole)],
        end_bound: &[RulePrincipal],
    ) -> Result<Space> {
        let now = self.space_now(id).await.revision;
        let auth = &self.hub.auth;
        auth.set_access(actor, id, now, visibility, rules, end_bound)
            .await
    }

    /// What the account holds in the space now, read from the store.
    async fn holds_here(&self, who: &User, id: SpaceId) -> PermSet {
        let rules = self.rules_of(id).await;
        let space = self.space_now(id).await;
        let subject = self.hub.principal(who).await.subject();
        access::space_permissions(&subject, &SpaceAccess::of(&space, &rules))
    }

    /// Gives the account an address that mail may go to.
    async fn takes_mail(&self, who: &User) {
        let mut row = self.row(who).await;
        row.email = Some(format!("{}@example.org", who.name));
        row.email_verified = true;
        self.hub.store.update_user(&row).await.unwrap();
    }
}

/// GX-16, DL-12: who leaves the galaxy has no access by the rule of a space
/// they made, whoever saved the access list since.
#[tokio::test]
async fn saving_the_access_list_keeps_a_rule_bound() {
    let w = world().await;
    let (g, viewer) = (w.analytics, SpaceRole::Viewer);
    let collaborator = SpaceRole::Collaborator;
    let gpub = w
        .person("gpub", ServerRole::Publisher, Some("publisher"))
        .await;
    let id = w.made_by("report", &gpub).await.id;
    let gown = w.hub.principal(&w.gown).await;
    let (creator, other) = (user(&gpub), user(&w.plain));
    let bound_now = async || {
        let rules = w.rules_of(id).await;
        let of_creator: Vec<_> = rules.iter().filter(|r| r.principal == creator).collect();
        assert!(of_creator.len() < 2);
        of_creator.first().map(|r| r.galaxy_bound)
    };
    let deploys = async || w.holds_here(&gpub, id).await.contains(Perm::SpaceDeploy);
    assert!(deploys().await);

    // A list that does not name the creator, as an older client sends it.
    let open = Visibility::AllUsers;
    let saved = w.save(&gown, id, open, &[(other, viewer)], &[]).await;
    assert_eq!(saved.unwrap().visibility, open);
    assert_eq!(bound_now().await, Some(true));
    assert_eq!(w.rules_of(id).await.len(), 2);
    assert!(deploys().await);
    // The event tells what stayed beside the list.
    let events = w.hub.events.details("access.changed");
    assert_eq!(events[0]["rules"].as_array().unwrap().len(), 1);
    assert_eq!(
        events[0]["galaxy_bound"][0]["user_id"],
        gpub.id.to_string(),
        "{events:?}"
    );
    assert_eq!(events[0]["end_bound"], serde_json::Value::Null);

    // The creator leaves the galaxy; saving brings nothing back.
    let private = Visibility::Private;
    w.remove(&gown, g, creator).await.unwrap();
    assert!(!deploys().await);
    let saved = w.save(&gown, id, private, &[(other, viewer)], &[]).await;
    saved.unwrap();
    assert_eq!(bound_now().await, Some(true));
    assert!(w.holds_here(&gpub, id).await.is_empty());

    // It ends when it is asked to, and the other rule stays.
    let ended = w
        .save(&gown, id, private, &[(other, viewer)], &[creator])
        .await;
    ended.unwrap();
    assert_eq!(bound_now().await, None);
    assert_eq!(w.rules_of(id).await.len(), 1);
    let events = w.hub.events.details("access.changed");
    assert_eq!(events[2]["end_bound"][0]["user_id"], gpub.id.to_string());
    assert_eq!(events[2]["galaxy_bound"], serde_json::Value::Null);
    w.put(&gown, g, creator, "publisher").await.unwrap();
    assert!(!deploys().await);

    // Named in the list, the rule is the account's own from then on.
    let id = w.made_by("weekly", &gpub).await.id;
    let named = [(creator, collaborator)];
    w.save(&gown, id, private, &named, &[]).await.unwrap();
    let rules = w.rules_of(id).await;
    assert_eq!(rules.len(), 1);
    assert!(!rules[0].galaxy_bound);
    w.remove(&gown, g, creator).await.unwrap();
    let held = w.holds_here(&gpub, id).await;
    assert!(held.contains(Perm::SpaceDeploy));
}

/// AC-18 for a rule that is bound: ending it is taking a rule away, and
/// naming its account gives a rule that counts outside the galaxy, with the
/// same role too.
#[tokio::test]
async fn a_bound_rule_is_ended_and_unbound_by_who_holds_its_role() {
    let w = world().await;
    let auth = &w.hub.auth;
    let adm = w.hub.principal(&w.adm).await;
    let gpub = w
        .person("gpub", ServerRole::Publisher, Some("publisher"))
        .await;
    let id = w.made_by("report", &gpub).await.id;
    // Decides who opens the space, and does not deploy to it.
    let keeper = role_of(RoleKind::Space, "keeper", &[], None);
    let viewer = w.hub.store.role(RoleKind::Space, "viewer").await.unwrap();
    let RolePerms::Set(viewer) = viewer.unwrap().permissions else {
        panic!("the viewer role holds a set");
    };
    let mut perms: Vec<String> = viewer.iter().map(|p| p.to_string()).collect();
    perms.push("space.access.manage".to_owned());
    let keeper = NewRole {
        permissions: perms,
        ..keeper
    };
    let keeper = auth.create_role(&adm, keeper).await.unwrap();
    let keeper = SpaceRole::parse(&keeper.key).unwrap();
    let mine = (user(&w.plain), keeper);
    let private = Visibility::Private;
    w.save(&adm, id, private, &[mine], &[]).await.unwrap();
    let actor = w.hub.principal(&w.plain).await;
    let creator = user(&gpub);
    let before = (w.space_now(id).await, w.rules_of(id).await);

    let refused = async |rules: &[(RulePrincipal, SpaceRole)], end: &[RulePrincipal]| {
        let checked = auth.check_access(&actor, id, private, rules, end).await;
        assert_eq!(code(checked), Err(ErrorCode::RoleNotHeld), "{rules:?}");
        let saved = w.save(&actor, id, private, rules, end).await;
        assert_eq!(code(saved), Err(ErrorCode::RoleNotHeld), "{rules:?}");
        assert_eq!((w.space_now(id).await, w.rules_of(id).await), before);
    };
    refused(&[mine], &[creator]).await;
    refused(&[mine, (creator, SpaceRole::Collaborator)], &[]).await;
    refused(&[mine, (creator, SpaceRole::Viewer)], &[]).await;
    refused(&[mine, (creator, SpaceRole::Viewer)], &[creator]).await;
    // Also when the rule gives nothing, as its account left the galaxy.
    let gown = w.hub.principal(&w.gown).await;
    w.remove(&gown, w.analytics, creator).await.unwrap();
    refused(&[mine, (creator, SpaceRole::Collaborator)], &[]).await;
    refused(&[mine], &[creator]).await;
    // What leaves the rule alone is the keeper's to do.
    let saved = w.save(&actor, id, Visibility::AllUsers, &[mine], &[]).await;
    saved.unwrap();
    assert!(w.rules_of(id).await.iter().any(|r| r.galaxy_bound));
    // To end the rule of an account that has none changes nothing.
    let none = [user(&w.gmem), RulePrincipal::User(UserId::new())];
    let saved = w
        .save(&actor, id, Visibility::AllUsers, &[mine], &none)
        .await;
    saved.unwrap();
    assert_eq!(w.rules_of(id).await, before.1);
    // Who holds the role ends it.
    w.save(&gown, id, private, &[mine], &[creator])
        .await
        .unwrap();
    assert_eq!(w.rules_of(id).await.len(), 1);
}

/// GX-17, GX-18: what each move asks of who starts it.
#[tokio::test]
async fn who_may_move_a_space() {
    let w = world().await;
    let auth = &w.hub.auth;
    let owner = w
        .person("pub-owner", ServerRole::Publisher, Some("publisher"))
        .await;
    let gpub = w
        .person("gpub", ServerRole::Publisher, Some("publisher"))
        .await;
    let vwr = w.person("vwr", ServerRole::Viewer, None).await;
    let sales = w.hub.space("sales", &owner, Visibility::Private).await;
    let analytics = w.galaxy(w.analytics).await;
    let finance = w.galaxy(w.finance).await;
    let owner = w.hub.principal(&owner).await;
    let adopt = async |actor: &Principal, galaxy: &Galaxy, space: &Space| {
        code(auth.may_adopt(actor, galaxy, space).await)
    };
    let forbidden = Err(ErrorCode::AuthForbidden);

    // In: the owner, and an administrator.
    let adm = w.hub.principal(&w.adm).await;
    assert_eq!(adopt(&owner, &analytics, &sales).await, Ok(()));
    assert_eq!(adopt(&adm, &analytics, &sales).await, Ok(()));
    // One half of what it needs, and the other.
    let gpub = w.hub.principal(&gpub).await;
    let unseen = Err(ErrorCode::RequestNotFound);
    assert_eq!(adopt(&gpub, &analytics, &sales).await, unseen);
    let open = w.hub.space("open", &w.gmem, Visibility::AllUsers).await;
    w.hub
        .grant(&open, user(&gpub.user), SpaceRole::Collaborator)
        .await;
    assert_eq!(adopt(&gpub, &analytics, &open).await, forbidden);
    let gmem = w.hub.principal(&w.gmem).await;
    assert_eq!(adopt(&gmem, &analytics, &open).await, forbidden);
    let no_galaxy = Err(ErrorCode::GalaxyNotFound);
    assert_eq!(adopt(&owner, &finance, &sales).await, no_galaxy);
    // A token for the one space covers nothing in a galaxy; one that deploys
    // everywhere covers both halves.
    let token = scoped(&owner, &["deploy:sales"]);
    assert_eq!(adopt(&token, &analytics, &sales).await, forbidden);
    let token = scoped(&owner, &["deploy"]);
    assert_eq!(adopt(&token, &analytics, &sales).await, Ok(()));
    // A space that has moved.
    let to = MoveTo::Galaxy(w.analytics);
    let moved = w
        .hub
        .store
        .move_space(
            sales.id,
            1,
            to,
            w.hub.now(),
            &openseat_store::conformance::galaxies::move_events(sales.id),
        )
        .await;
    let sales = moved.unwrap().space;
    let again = auth.may_adopt(&adm, &analytics, &sales).await.unwrap_err();
    assert_eq!(again.code, ErrorCode::SpaceGalaxyOwned);
    assert!(again.message.contains("moved out of it first"), "{again}");

    // Out: an administrator of the galaxy offers.
    let gadm = w.hub.principal(&w.gadm).await;
    let offer = async |actor: &Principal, space: &Space| code(auth.may_offer(actor, space).await);
    assert_eq!(offer(&gadm, &sales).await, Ok(()));
    assert_eq!(offer(&gpub, &sales).await, forbidden);
    assert_eq!(
        offer(&scoped(&gadm, &["deploy:sales"]), &sales).await,
        forbidden
    );
    let plain = w.hub.principal(&w.plain).await;
    assert_eq!(offer(&plain, &sales).await, unseen);
    let not_in = Err(ErrorCode::GalaxySpaceNotIn);
    assert_eq!(offer(&adm, &open).await, not_in);

    // The account it names accepts, if it may own a space.
    let now = w.hub.now();
    let to = |who: &User| SpaceOffer {
        space_id: sales.id,
        created_at: now,
        updated_at: now,
        revision: 1,
        to_user: who.id,
        by_user: w.gadm.id,
        expires_at: now + 1000,
    };
    let accept = async |actor: &Principal, offer: &SpaceOffer| {
        code(auth.may_accept(actor, offer, &sales).await)
    };
    assert_eq!(accept(&plain, &to(&w.plain)).await, Ok(()));
    let vwr_too = w.hub.principal(&vwr).await;
    assert_eq!(accept(&vwr_too, &to(&vwr)).await, forbidden);
    let token = scoped(&plain, &["deploy:sales"]);
    assert_eq!(accept(&token, &to(&w.plain)).await, forbidden);
    // Nobody else learns of it, an administrator and who made it included,
    // whether they may own a space or not, and when it is past its time.
    let unknown = Err(ErrorCode::OfferNotFound);
    for other in [&adm, &gadm, &vwr_too] {
        assert_eq!(accept(other, &to(&w.plain)).await, unknown);
    }
    let offered = to(&w.plain);
    w.hub.store.put_offer(&offered).await.unwrap();
    w.hub.clock.advance(999);
    assert_eq!(accept(&plain, &offered).await, Ok(()));
    w.hub.clock.advance(1);
    assert_eq!(accept(&plain, &offered).await, Err(ErrorCode::OfferExpired));
    assert_eq!(accept(&adm, &offered).await, unknown);
}

/// GX-18: an offer does not outlive the power it was made with. The maker is
/// asked again where it is listed and where it is accepted, and the answer
/// is that of no offer.
#[tokio::test]
async fn an_offer_stands_while_its_maker_may_make_it() {
    let w = world().await;
    let auth = &w.hub.auth;
    let g = w.analytics;
    let team = w.hub.group("team", &[&w.gmem]).await;
    let adm = w.hub.principal(&w.adm).await;
    let gown = w.hub.principal(&w.gown).await;
    let plain = w.hub.principal(&w.plain).await;
    let space = async || w.space_now(w.ingest.id).await;
    let to_plain = SpaceOffer {
        space_id: w.ingest.id,
        created_at: 1,
        updated_at: 1,
        revision: 1,
        to_user: w.plain.id,
        by_user: w.gown.id,
        expires_at: w.hub.now() + 1000,
    };
    let none = auth.may_accept(&adm, &to_plain, &w.ingest).await;
    let none = none.unwrap_err();
    assert_eq!(none.code, ErrorCode::OfferNotFound);
    // Offered by `who`, it stands until `end` is done.
    let stands = async |offer: &SpaceOffer| {
        let answer = auth.may_accept(&plain, offer, &space().await).await;
        let listed = auth.offers_to(&plain).await.unwrap();
        match answer {
            Ok(()) => {
                assert_eq!(listed, [(offer.clone(), space().await)]);
                true
            }
            Err(error) => {
                assert_eq!(error, none);
                assert_eq!(listed, []);
                false
            }
        }
    };
    let ends = || w.hub.events.details("space.offer_ended");

    // An administrator of the galaxy who becomes a member of it.
    let gadm = w.hub.principal(&w.gadm).await;
    let offer = auth.offer_space(&gadm, &space().await, &w.plain).await;
    let offer = offer.unwrap();
    assert!(stands(&offer).await);
    // A live one is not replaced, by whoever.
    let second = auth.offer_space(&gown, &space().await, &w.gmem).await;
    assert_eq!(code(second), Err(ErrorCode::ConflictRevision));
    assert_eq!(ends().len(), 0);
    w.member(g, user(&w.gadm), Some("member")).await;
    assert!(!stands(&offer).await);

    // A dead one is, by an account that may offer through a group.
    w.member(g, RulePrincipal::Group(team.id), Some("admin"))
        .await;
    let by_team = w.hub.principal(&w.gmem).await;
    let offer = auth.offer_space(&by_team, &space().await, &w.plain).await;
    let offer = offer.unwrap();
    assert_eq!(ends().len(), 1);
    assert_eq!(ends()[0]["reason"], "maker_may_not");
    assert_eq!(ends()[0]["by_user_id"], w.gadm.id.to_string());
    assert!(stands(&offer).await);
    w.set_members(&adm, &team, &[]).await.unwrap();
    assert!(!stands(&offer).await);

    // Who still may offer spaces, and no longer holds everything in one.
    let role = ["galaxy.open", "galaxy.spaces.transfer"];
    let mover = galaxy_role("mover", &role, Some("viewer"));
    auth.create_galaxy_role(&adm, mover).await.unwrap();
    // The other way round.
    let holder = galaxy_role("holder", &role[..1], Some("owner"));
    auth.create_galaxy_role(&adm, holder).await.unwrap();
    for less in ["mover", "holder"] {
        w.put(&adm, g, user(&w.gadm), "admin").await.unwrap();
        let gadm = w.hub.principal(&w.gadm).await;
        let offer = auth.offer_space(&gadm, &space().await, &w.plain).await;
        let offer = offer.unwrap();
        assert!(stands(&offer).await);
        w.put(&adm, g, user(&w.gadm), less).await.unwrap();
        assert!(!stands(&offer).await, "{less}");
        auth.withdraw_offer(&gown, &space().await).await.unwrap();
    }

    // Disabled, and enabled again.
    let offer = auth.offer_space(&gown, &space().await, &w.plain).await;
    let offer = offer.unwrap();
    for (disabled, want) in [(true, false), (false, true)] {
        let mut row = w.row(&w.gown).await;
        row.disabled = disabled;
        w.hub.store.update_user(&row).await.unwrap();
        assert_eq!(stands(&offer).await, want, "disabled: {disabled}");
    }
    // An account that is no more, and an offer of another space.
    let gone = SpaceOffer {
        by_user: UserId::new(),
        ..offer.clone()
    };
    let other = SpaceOffer {
        space_id: SpaceId::new(),
        ..offer.clone()
    };
    for dead in [gone, other] {
        let answer = auth.may_accept(&plain, &dead, &space().await).await;
        assert_eq!(answer, Err(none.clone()));
    }
    // The space is a person's by now.
    let own = w.hub.space("own", &w.gown, Visibility::Private).await;
    let of_own = SpaceOffer {
        space_id: own.id,
        ..offer.clone()
    };
    let answer = auth.may_accept(&plain, &of_own, &own).await;
    assert_eq!(answer, Err(none.clone()));

    // Past its time it may be made again.
    w.hub.clock.advance(offer.expires_at - w.hub.now());
    assert_eq!(auth.offers_to(&plain).await.unwrap(), []);
    let again = auth.offer_space(&gown, &space().await, &w.plain).await;
    assert!(stands(&again.unwrap()).await);
    assert_eq!(ends().pop().unwrap()["reason"], "expired");
}

/// Whoever may offer the galaxy's spaces withdraws an offer, and the account
/// it is made to declines it, the very one it read.
#[tokio::test]
async fn who_ends_an_offer() {
    let w = world().await;
    let auth = &w.hub.auth;
    let gown = w.hub.principal(&w.gown).await;
    let gadm = w.hub.principal(&w.gadm).await;
    let gmem = w.hub.principal(&w.gmem).await;
    let plain = w.hub.principal(&w.plain).await;
    let space = &w.ingest;
    let offer = auth.offer_space(&gown, space, &w.plain).await.unwrap();
    let stored = async || w.hub.store.offer(space.id).await.unwrap();

    let withdrawn = auth.withdraw_offer(&gmem, space).await;
    assert_eq!(code(withdrawn), Err(ErrorCode::AuthForbidden));
    let withdrawn = auth.withdraw_offer(&plain, space).await;
    assert_eq!(code(withdrawn), Err(ErrorCode::RequestNotFound));
    for other in [&gown, &gadm, &gmem] {
        let declined = auth.decline_offer(other, &offer, space).await;
        assert_eq!(code(declined), Err(ErrorCode::OfferNotFound));
    }
    assert_eq!(stored().await, Some(offer.clone()));
    auth.withdraw_offer(&gadm, space).await.unwrap();
    assert_eq!(stored().await, None);
    let again = auth.withdraw_offer(&gadm, space).await;
    assert_eq!(code(again), Err(ErrorCode::OfferNotFound));

    // The offer that was read is gone, and another stands.
    w.hub.clock.advance(1);
    let later = auth.offer_space(&gown, space, &w.plain).await.unwrap();
    let declined = auth.decline_offer(&plain, &offer, space).await;
    assert_eq!(code(declined), Err(ErrorCode::OfferNotFound));
    assert_eq!(stored().await, Some(later.clone()));
    auth.decline_offer(&plain, &later, space).await.unwrap();
    assert_eq!(stored().await, None);

    assert_eq!(w.hub.events.count("space.offered"), 2);
    let ends = w.hub.events.details("space.offer_ended");
    let whys: Vec<_> = ends.iter().map(|d| d["reason"].clone()).collect();
    assert_eq!(whys, ["withdrawn", "declined"]);
    assert_eq!(ends[1]["galaxy_id"], w.analytics.to_string());
    assert_eq!(ends[1]["to_user_id"], w.plain.id.to_string());
}

/// AC-18 for the moves: a galaxy's owners hold everything in its spaces, and
/// so does the account that takes a space. Who gives a space away holds
/// everything in it.
#[tokio::test]
async fn a_move_gives_no_more_than_its_actor_holds() {
    let w = world().await;
    let auth = &w.hub.auth;
    let adm = w.hub.principal(&w.adm).await;
    // May delete another's space, and owns the galaxy it would go to.
    let cleaner = role_of(
        RoleKind::Space,
        "cleaner",
        &["space.open", "space.delete"],
        None,
    );
    let cleaner = auth.create_role(&adm, cleaner).await.unwrap();
    let sales = w.hub.space("sales", &w.plain, Visibility::Private).await;
    let cleaner = SpaceRole::parse(&cleaner.key).unwrap();
    w.hub.grant(&sales, user(&w.gown), cleaner).await;
    let gown = w.hub.principal(&w.gown).await;
    let galaxy = w.galaxy(w.analytics).await;
    let answer = auth.may_adopt(&gown, &galaxy, &sales).await.unwrap_err();
    assert_eq!(answer.code, ErrorCode::RoleNotHeld);
    let says = "You cannot move the space `sales`: whoever gets it holds everything in it";
    assert!(answer.message.starts_with(says), "{answer}");
    // A co-owner holds all there is, and does not take the space away from
    // the account that owns it. Neither does one by a group.
    let gated = Err(ErrorCode::AuthForbidden);
    w.hub.grant(&sales, user(&w.gown), SpaceRole::Owner).await;
    let answer = auth.may_adopt(&gown, &galaxy, &sales).await;
    assert_eq!(code(answer), gated);
    let leads = w.hub.group("leads", &[&w.gadm]).await;
    let leads = RulePrincipal::Group(leads.id);
    w.hub.grant(&sales, leads, SpaceRole::Owner).await;
    let gadm = w.hub.principal(&w.gadm).await;
    let answer = auth.may_adopt(&gadm, &galaxy, &sales).await;
    assert_eq!(code(answer), gated);
    // An administrator does, unless the token holds less.
    auth.may_adopt(&adm, &galaxy, &sales).await.unwrap();
    let deploys = scoped(&adm, &["deploy"]);
    let answer = auth.may_adopt(&deploys, &galaxy, &sales).await;
    assert_eq!(code(answer), gated);

    // May offer spaces and holds nothing in them.
    let door = ["galaxy.open", "galaxy.spaces.transfer"];
    auth.create_galaxy_role(&adm, galaxy_role("mover", &door, Some("viewer")))
        .await
        .unwrap();
    w.put(&adm, w.analytics, user(&w.gmem), "mover")
        .await
        .unwrap();
    let mover = w.hub.principal(&w.gmem).await;
    let answer = auth.may_offer(&mover, &w.ingest).await.unwrap_err();
    assert_eq!(answer.code, ErrorCode::RoleNotHeld);
    let says = "You cannot offer the space `ingest`: whoever gets it holds everything in it";
    assert!(answer.message.starts_with(says), "{answer}");
    assert_eq!(w.hub.events.count("role.denied"), 2);
}

/// Both halves of a move held through groups, tokens that cover less than
/// the person holds, and an owner this release does not know.
#[tokio::test]
async fn moves_by_groups_tokens_and_of_an_unknown_owner() {
    let w = world().await;
    let auth = &w.hub.auth;
    let (g, galaxy) = (w.analytics, w.galaxy(w.analytics).await);
    let team = w.hub.group("team", &[&w.plain]).await;
    let own = w.hub.space("own", &w.plain, Visibility::Private).await;
    let now = async || w.hub.principal(&w.plain).await;
    let adopt =
        async |actor: &Principal, space: &Space| code(auth.may_adopt(actor, &galaxy, space).await);
    let offer = async |actor: &Principal, space: &Space| code(auth.may_offer(actor, space).await);
    let forbidden = Err(ErrorCode::AuthForbidden);

    assert_eq!(
        adopt(&now().await, &own).await,
        Err(ErrorCode::GalaxyNotFound)
    );
    assert_eq!(
        offer(&now().await, &w.ingest).await,
        Err(ErrorCode::RequestNotFound)
    );
    let of_team = RulePrincipal::Group(team.id);
    for (role, adopts, offers) in [
        ("member", forbidden, forbidden),
        ("publisher", Ok(()), forbidden),
        ("admin", Ok(()), Ok(())),
    ] {
        w.member(g, of_team, Some(role)).await;
        let actor = now().await;
        assert_eq!(adopt(&actor, &own).await, adopts, "{role}");
        assert_eq!(offer(&actor, &w.ingest).await, offers, "{role}");
    }

    // The team is an administrator of the galaxy now. What a token leaves out
    // is not there: `deploy` covers what an owner does in spaces.
    let stands = SpaceOffer {
        space_id: w.ingest.id,
        created_at: 1,
        updated_at: 1,
        revision: 1,
        to_user: w.plain.id,
        by_user: w.gown.id,
        expires_at: w.hub.now() + 1000,
    };
    for (scope, moves) in [
        ("read", forbidden),
        ("run", forbidden),
        ("deploy:own", forbidden),
        ("deploy", Ok(())),
    ] {
        let token = scoped(&now().await, &[scope]);
        assert_eq!(adopt(&token, &own).await, moves, "{scope}");
        assert_eq!(offer(&token, &w.ingest).await, moves, "{scope}");
        let accepted = auth.may_accept(&token, &stands, &w.ingest).await;
        assert_eq!(code(accepted), moves, "{scope}");
    }

    // A row of a later release. Only an administrator opens it here.
    let adm = w.hub.principal(&w.adm).await;
    let unknown = Space {
        owner: Owner::Unknown,
        ..own.clone()
    };
    let elsewhere = code(auth.may_offer(&adm, &unknown).await);
    assert!(elsewhere.is_err());
    assert_ne!(elsewhere, Err(ErrorCode::GalaxySpaceNotIn));
    assert_eq!(adopt(&adm, &unknown).await, elsewhere);
    let answer = auth.may_accept(&now().await, &stands, &unknown).await;
    assert_eq!(code(answer), Err(ErrorCode::OfferNotFound));
}

/// A bound rule that names a group is kept, ended and unbound as one that
/// names an account, a token gives no more than it covers against one, and a
/// list that was read earlier changes none.
#[tokio::test]
async fn a_bound_rule_of_a_group_a_token_and_a_stale_list() {
    let w = world().await;
    let auth = &w.hub.auth;
    let gown = w.hub.principal(&w.gown).await;
    let team = w.hub.group("team", &[&w.gmem]).await;
    let of_team = RulePrincipal::Group(team.id);
    let private = Visibility::Private;
    let collaborator = SpaceRole::Collaborator;
    let id = w.ingest.id;
    let bind = async || {
        let named = [(of_team, collaborator)];
        w.save(&gown, id, private, &named, &[]).await.unwrap();
        let bound = testing_galaxies::bind_rule(&w.hub.store, id, of_team).await;
        bound.unwrap();
    };
    let bound = async || {
        let rules = w.rules_of(id).await;
        let of_team = rules.iter().find(|r| r.principal == of_team);
        of_team.map(|r| r.galaxy_bound)
    };
    let deploys = async || {
        let held = w.holds_here(&w.gmem, id).await;
        held.contains(Perm::SpaceDeploy)
    };

    bind().await;
    assert!(deploys().await);
    w.save(&gown, id, private, &[], &[]).await.unwrap();
    assert_eq!(bound().await, Some(true));
    // The same id as an account's is another principal.
    let account = RulePrincipal::User(w.gmem.id);
    w.save(&gown, id, private, &[], &[account]).await.unwrap();
    assert_eq!(bound().await, Some(true));

    // A list read before the last save, and a token.
    let read = w.space_now(id).await;
    w.save(&gown, id, private, &[], &[]).await.unwrap();
    let before = (w.space_now(id).await, w.rules_of(id).await);
    let stale = auth
        .set_access(&gown, id, read.revision, private, &[], &[of_team])
        .await;
    assert_eq!(code(stale), Err(ErrorCode::ConflictRevision));
    for scope in ["read", "run", "deploy:sales"] {
        let token = scoped(&gown, &[scope]);
        for (rules, end) in [
            (&[(of_team, collaborator)][..], &[][..]),
            (&[], &[of_team]),
            (&[], &[]),
        ] {
            let saved = w.save(&token, id, private, rules, end).await;
            assert!(saved.is_err(), "{scope}");
        }
    }
    assert_eq!((w.space_now(id).await, w.rules_of(id).await), before);

    let ended = w.save(&gown, id, private, &[], &[of_team]).await;
    ended.unwrap();
    assert_eq!(bound().await, None);
    assert!(!deploys().await);

    // Named in the list, it counts without the galaxy.
    bind().await;
    let named = [(of_team, collaborator)];
    w.save(&gown, id, private, &named, &[]).await.unwrap();
    assert_eq!(bound().await, Some(false));
    w.remove(&gown, w.analytics, user(&w.gmem)).await.unwrap();
    assert!(deploys().await);
}

/// A dashboard token whose person has not signed in lately moves nothing.
#[tokio::test]
async fn a_move_needs_a_fresh_sign_in() {
    let w = world().await;
    let auth = &w.hub.auth;
    let own = w.hub.space("own", &w.adm, Visibility::Private).await;
    w.member(w.analytics, user(&w.adm), Some("owner")).await;
    let galaxy = w.galaxy(w.analytics).await;
    let (_, issued) = token_for(&w.hub, "adm").await;
    let from = Some(addr("192.0.2.1"));
    let actor = auth.authenticate_bearer(&issued.value, from).await.unwrap();
    w.hub.clock.advance(crate::dashboard::FRESH_SIGN_IN + 1);
    let stale = Err(ErrorCode::AuthRecentSigninRequired);
    assert_eq!(code(auth.may_adopt(&actor, &galaxy, &own).await), stale);
    for space in [&w.ingest, &own] {
        assert_eq!(code(auth.may_offer(&actor, space).await), stale);
    }
}

/// GX-60: no space is moved in while an older node is alive.
#[tokio::test]
async fn an_older_node_stops_a_move_in() {
    let w = world().await;
    let own = w.hub.space("own", &w.gown, Visibility::Private).await;
    let galaxy = w.galaxy(w.analytics).await;
    let gown = w.hub.principal(&w.gown).await;
    let auth = &w.hub.auth;
    auth.may_adopt(&gown, &galaxy, &own).await.unwrap();
    w.hub.member_of_release(1).await;
    let answer = auth.may_adopt(&gown, &galaxy, &own).await;
    assert_eq!(code(answer), Err(ErrorCode::GalaxyClusterMixed));
}

/// GX-21: `owner` is the direct owners of the galaxy; its other direct
/// members are listed by their space role, as if a rule named them.
#[tokio::test]
async fn the_mail_lists_with_a_galaxy() {
    let w = world().await;
    let g = w.analytics;
    let gpub = w
        .person("gpub", ServerRole::Publisher, Some("publisher"))
        .await;
    let second = w.person("two", ServerRole::Publisher, Some("owner")).await;
    // A galaxy admin whose server role reaches no more than a viewer.
    let vwr = w.person("vwr", ServerRole::Viewer, Some("admin")).await;
    let reader = w.person("reader", ServerRole::Publisher, None).await;
    let tim = w.person("tim", ServerRole::Publisher, None).await;
    let tom = w.person("tom", ServerRole::Publisher, None).await;
    let all = [
        &w.adm, &w.gown, &w.gadm, &w.gmem, &w.plain, &gpub, &second, &vwr, &reader, &tim, &tom,
    ];
    for who in all {
        w.takes_mail(who).await;
    }
    // The group holds more than `gmem` does and puts nobody on a list, not
    // `gmem` on another one.
    let team = w.hub.group("team", &[&tim, &tom, &w.gmem]).await;
    w.member(g, RulePrincipal::Group(team.id), Some("admin"))
        .await;
    w.member(w.finance, user(&reader), Some("owner")).await;

    let id = w.made_by("report", &gpub).await.id;
    let gown = w.hub.principal(&w.gown).await;
    // `tom` made one too, and is a member by the group: the rule counts.
    let toms = w.made_by("weekly", &tom).await.id;
    let (viewer, collaborator) = (SpaceRole::Viewer, SpaceRole::Collaborator);
    // A bound rule of a member by the group gives its own role, not what the
    // group holds in the galaxy.
    let named = [(user(&tim), viewer)];
    let saved = w.save(&gown, toms, Visibility::Private, &named, &[]).await;
    saved.unwrap();
    testing_galaxies::bind_rule(&w.hub.store, toms, user(&tim))
        .await
        .unwrap();
    let leads = w.hub.group("leads", &[&second]).await;
    let rules = [
        (user(&w.plain), collaborator),
        (user(&reader), viewer),
        // An owner stays on the one list, named by itself and in a group.
        (user(&w.gown), collaborator),
        (RulePrincipal::Group(leads.id), collaborator),
    ];
    let saved = w.save(&gown, id, Visibility::AllUsers, &rules, &[]).await;
    saved.unwrap();

    let store = Faulty::new(w.hub.store.clone());
    let recipients = StoreRecipients::new(Arc::new(store.clone()));
    let listed = async |space, role| {
        let found = recipients.resolve(space, role).await.unwrap();
        let names = found.iter().map(|r| r.address.local().to_owned());
        names.collect::<Vec<_>>()
    };
    use MailRole::{Collaborators, Owner as Owners, Viewers};
    assert_eq!(listed(id, Owners).await, ["gown", "two"]);
    let deploy = ["gadm", "gpub", "pub-plain"];
    assert_eq!(listed(id, Collaborators).await, deploy);
    assert_eq!(listed(id, Viewers).await, ["gmem", "reader", "vwr"]);
    assert_eq!(listed(toms, Owners).await, ["gown", "two"]);
    assert_eq!(listed(toms, Collaborators).await, ["gadm", "tom"]);
    assert_eq!(listed(toms, Viewers).await, ["gmem", "gpub", "tim", "vwr"]);

    // An owner who is disabled, and a creator who left.
    let mut off = w.row(&second).await;
    off.disabled = true;
    w.hub.store.update_user(&off).await.unwrap();
    assert_eq!(listed(id, Owners).await, ["gown"]);
    w.member(g, user(&gpub), None).await;
    assert_eq!(listed(id, Collaborators).await, ["gadm", "pub-plain"]);
    assert_eq!(listed(id, Viewers).await, ["gmem", "reader", "vwr"]);
}

/// The lists of a galaxy with many members ask the store no more often than
/// those of one with few.
#[tokio::test]
async fn a_mail_list_asks_the_store_as_often_for_many_as_for_few() {
    let w = world().await;
    let store = Faulty::new(w.hub.store.clone());
    let recipients = StoreRecipients::new(Arc::new(store.clone()));
    let methods = [
        "user",
        "list_users",
        "galaxy_members",
        "list_group_members",
        "list_groups_of_user",
        "galaxy_roles_of_user",
    ];
    let asked = async || {
        let count = || methods.map(|method| store.calls(method));
        let before = count();
        for role in [MailRole::Owner, MailRole::Collaborators, MailRole::Viewers] {
            recipients.resolve(w.ingest.id, role).await.unwrap();
        }
        let now = count();
        std::array::from_fn::<_, 6, _>(|i| now[i] - before[i])
    };
    let few = asked().await;
    assert!(few[2] > 0, "{few:?}");
    for i in 0..12 {
        let name = format!("more-{i}");
        let role = ["member", "admin", "publisher"][i % 3];
        let who = w.person(&name, ServerRole::Publisher, Some(role)).await;
        w.takes_mail(&who).await;
    }
    let list = recipients.resolve(w.ingest.id, MailRole::Viewers).await;
    assert_eq!(list.unwrap().len(), 8);
    assert_eq!(asked().await, few);
}

/// Who makes a space may show it to others only what it holds in it itself,
/// as [`Auth::set_access`] asks.
#[tokio::test]
async fn a_new_space_is_opened_by_who_holds_what_that_gives() {
    let w = world().await;
    let auth = &w.hub.auth;
    // A member that the galaxy gives nothing in its spaces.
    let adm = w.hub.principal(&w.adm).await;
    let opens = galaxy_role("opens", &["galaxy.open"], None);
    auth.create_galaxy_role(&adm, opens).await.unwrap();
    w.put(&adm, w.analytics, user(&w.plain), "opens")
        .await
        .unwrap();
    let plain = w.hub.principal(&w.plain).await;
    let name = "board".parse().unwrap();
    let made = |rules| SpaceAccess {
        owner: Owner::Galaxy(w.analytics),
        visibility: Visibility::Private,
        rules,
    };
    let rule = openseat_store::model::creators_rule(SpaceId::new(), w.plain.id, 0);
    let ask = |rules, to| code(auth.check_new_visibility(&plain, &name, &made(rules), to));
    for to in [Visibility::AllUsers, Visibility::Public] {
        assert_eq!(ask(&[], to), Err(ErrorCode::RoleNotHeld), "{to:?}");
        assert_eq!(ask(std::slice::from_ref(&rule), to), Ok(()), "{to:?}");
    }
    assert_eq!(ask(&[], Visibility::Private), Ok(()));
}
