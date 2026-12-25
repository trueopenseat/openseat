//! A write on a revision the caller names is checked against the row at
//! that revision: a revision ahead of the row is refused when the row is
//! read, not accepted once the row reaches it. And what the checks of
//! AC-18 cover when a group is made or deleted.

use crate::Principal;
use crate::access::{self, SpaceAccess, Who, visible_spaces};
use crate::admin::UserChange;
use crate::permissions::Act;
use crate::recipients::StoreRecipients;
use crate::roles::{NewRole, RoleChange};
use crate::testing::{Hub, hub};
use openseat_store::model::{
    IdentityId, Principal as RulePrincipal, ServerRole, Space, SpaceRole, User,
};
use openseat_store::repo::{AccessRepo, GroupRepo, RoleRepo, SpaceRepo, UserRepo};
use openseat_store::testing_faults::Faulty;
use openseat_store::testing_galaxies;
use openseat_types::id::{GalaxyId, UserId};
use openseat_types::mail::MailRole;
use openseat_types::permissions::RoleKind;
use openseat_types::ports::Recipients;
use openseat_types::project::Visibility;
use openseat_types::{ErrorCode, Result};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

/// Runs `call` with `method` held, and `change` while it is held: what a
/// writer does between a caller's checks and its write. A call that is
/// refused before it gets there is answered at once, and `change` follows.
async fn with_the_write_held<T>(
    store: &Faulty,
    method: &'static str,
    call: impl Future<Output = Result<T>>,
    change: impl Future<Output = ()>,
) -> Result<T> {
    store.hold(method, 1);
    let mut call = std::pin::pin!(call);
    let early = loop {
        tokio::select! {
            answer = &mut call => break Some(answer),
            () = tokio::time::sleep(Duration::from_millis(5)) => {
                if store.held(method) == 1 {
                    break None;
                }
            }
        }
    };
    change.await;
    store.let_go(method);
    match early {
        Some(answer) => answer,
        None => call.await,
    }
}

#[track_caller]
fn refused_as_stale<T>(answer: Result<T>) {
    match answer {
        Ok(_) => panic!("written on a revision that the checks did not see"),
        Err(error) => assert_eq!(error.code, ErrorCode::ConflictRevision, "{error}"),
    }
}

fn server_role(name: &str, perms: &[&str]) -> NewRole {
    NewRole {
        kind: RoleKind::Server,
        name: name.to_owned(),
        description: String::new(),
        permissions: perms.iter().map(|p| (*p).to_owned()).collect(),
        reach: None,
        every_space: None,
    }
}

/// An administrator, and an account that manages accounts and groups and
/// no more.
struct Cast {
    hub: Hub,
    admin: Principal,
    manager: Principal,
}

async fn cast() -> Cast {
    let hub = hub().await;
    let first = hub.user("adm", ServerRole::Admin).await;
    let admin = hub.principal(&first).await;
    let made = hub
        .auth
        .create_role(
            &admin,
            server_role(
                "account-manager",
                &[
                    "server.users.read",
                    "server.users.manage",
                    "server.groups.read",
                    "server.groups.manage",
                ],
            ),
        )
        .await
        .unwrap();
    let manager = hub
        .user("manager", ServerRole::parse(&made.key).unwrap())
        .await;
    // Principals made after the role, so that their snapshots hold it.
    let manager = hub.principal(&manager).await;
    let admin = hub.principal(&first).await;
    Cast {
        hub,
        admin,
        manager,
    }
}

/// The account made an administrator, as another writer would.
async fn promote(hub: &Hub, user: &User) {
    let mut row = hub.store.user(user.id).await.unwrap().unwrap();
    row.role = ServerRole::Admin;
    hub.store.update_user(&row).await.unwrap();
}

#[tokio::test]
async fn a_reset_on_a_revision_ahead_does_not_take_over_a_promoted_account() {
    let cast = cast().await;
    let target = cast.hub.user("target", ServerRole::Viewer).await;
    let (auth, store) = cast.hub.faulty().await;
    let answer = with_the_write_held(
        &store,
        "update_user",
        auth.reset_password(&cast.manager, target.id, target.revision + 1),
        promote(&cast.hub, &target),
    )
    .await;
    refused_as_stale(answer);
    let row = cast.hub.store.user(target.id).await.unwrap().unwrap();
    assert_eq!(row.password_hash, target.password_hash);
}

#[tokio::test]
async fn a_change_of_an_account_on_a_revision_ahead_is_refused() {
    let cast = cast().await;
    let target = cast.hub.user("target", ServerRole::Viewer).await;
    let (auth, store) = cast.hub.faulty().await;
    let change = UserChange {
        disabled: Some(true),
        ..UserChange::default()
    };
    let answer = with_the_write_held(
        &store,
        "update_user_keeping_an_admin",
        auth.update_user(&cast.manager, target.id, target.revision + 1, change),
        promote(&cast.hub, &target),
    )
    .await;
    refused_as_stale(answer);
    assert!(
        !cast
            .hub
            .store
            .user(target.id)
            .await
            .unwrap()
            .unwrap()
            .disabled
    );
}

#[tokio::test]
async fn a_delete_of_an_account_on_a_revision_ahead_is_refused() {
    let cast = cast().await;
    let target = cast.hub.user("target", ServerRole::Viewer).await;
    let (auth, store) = cast.hub.faulty().await;
    let answer = with_the_write_held(
        &store,
        "delete_user_keeping_an_admin",
        auth.delete_user(&cast.manager, target.id, target.revision + 1),
        promote(&cast.hub, &target),
    )
    .await;
    refused_as_stale(answer);
    assert!(cast.hub.store.user(target.id).await.unwrap().is_some());
}

/// The administrator's widening of a group's role, as a write of the row.
async fn widen(hub: &Hub, group: &openseat_store::model::Group) {
    hub.store
        .set_group_server_role(group.id, group.revision, Some(("admin", 1)), hub.now())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_member_added_on_a_revision_ahead_does_not_get_the_widened_role() {
    let cast = cast().await;
    let group = cast.hub.group("team", &[]).await;
    let (auth, store) = cast.hub.faulty().await;
    let me = [cast.manager.user.id];
    let ahead = group.revision + 1;
    // As the route for a group does, and the store call for the row and
    // members alone.
    let answer = with_the_write_held(
        &store,
        "write_group",
        auth.update_group_with_role(&cast.manager, group.id, ahead, "team", &me, None),
        widen(&cast.hub, &group),
    )
    .await;
    refused_as_stale(answer);
    assert!(
        cast.hub
            .store
            .list_group_members(group.id)
            .await
            .unwrap()
            .is_empty()
    );

    let other = cast.hub.group("others", &[]).await;
    let answer = with_the_write_held(
        &store,
        "write_group",
        auth.update_group(&cast.manager, other.id, other.revision + 1, "others", &me),
        widen(&cast.hub, &other),
    )
    .await;
    refused_as_stale(answer);
    assert!(
        cast.hub
            .store
            .list_group_members(other.id)
            .await
            .unwrap()
            .is_empty()
    );
}

/// Another writer renames the group.
async fn rename(hub: &Hub, group: &openseat_store::model::Group, to: &str) {
    let mut row = group.clone();
    row.name = to.to_owned();
    hub.store.update_group(&row).await.unwrap();
}

#[tokio::test]
async fn a_group_s_role_on_a_revision_ahead_is_refused() {
    let cast = cast().await;
    let group = cast.hub.group("team", &[]).await;
    let (auth, store) = cast.hub.faulty().await;
    let answer = with_the_write_held(
        &store,
        "set_group_server_role",
        auth.set_group_role(&cast.admin, group.id, group.revision + 1, Some("publisher")),
        rename(&cast.hub, &group, "renamed"),
    )
    .await;
    refused_as_stale(answer);
    assert_eq!(cast.hub.store.group_server_roles().await.unwrap(), []);
}

#[tokio::test]
async fn a_delete_of_a_group_on_a_revision_ahead_is_refused() {
    let cast = cast().await;
    let group = cast.hub.group("team", &[]).await;
    let (auth, store) = cast.hub.faulty().await;
    let answer = with_the_write_held(
        &store,
        "delete_group",
        auth.delete_group(&cast.manager, group.id, group.revision + 1),
        widen(&cast.hub, &group),
    )
    .await;
    refused_as_stale(answer);
    assert!(cast.hub.store.group(group.id).await.unwrap().is_some());
}

#[tokio::test]
async fn an_edit_of_a_role_on_a_revision_ahead_is_refused() {
    let cast = cast().await;
    let role = cast
        .hub
        .auth
        .create_role(&cast.admin, server_role("ops", &["server.users.read"]))
        .await
        .unwrap();
    let (auth, store) = cast.hub.faulty().await;
    let admin = cast.hub.principal(&cast.admin.user).await;
    let described = |text: &str| RoleChange {
        description: Some(text.to_owned()),
        ..RoleChange::default()
    };
    let answer = with_the_write_held(
        &store,
        "update_role",
        auth.update_role(
            &admin,
            RoleKind::Server,
            "ops",
            role.revision + 1,
            described("mine"),
        ),
        async {
            cast.hub
                .auth
                .update_role(
                    &admin,
                    RoleKind::Server,
                    "ops",
                    role.revision,
                    described("theirs"),
                )
                .await
                .unwrap();
        },
    )
    .await;
    refused_as_stale(answer);
    let row = cast
        .hub
        .store
        .role(RoleKind::Server, &role.key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.description, "theirs");
}

#[tokio::test]
async fn a_change_of_access_on_a_revision_ahead_is_refused() {
    let cast = cast().await;
    let owner = cast.hub.user("owner", ServerRole::Publisher).await;
    let space = cast.hub.space("sales", &owner, Visibility::Private).await;
    let actor = cast.hub.principal(&owner).await;
    let (auth, store) = cast.hub.faulty().await;
    let answer = with_the_write_held(
        &store,
        "update_space",
        auth.set_access(
            &actor,
            space.id,
            space.revision + 1,
            Visibility::AllUsers,
            &[],
        ),
        async {
            let mut row = space.clone();
            row.title = Some("Sales".to_owned());
            cast.hub.store.update_space(&row).await.unwrap();
        },
    )
    .await;
    refused_as_stale(answer);
    let row = cast.hub.store.space(space.id).await.unwrap().unwrap();
    assert_eq!(row.visibility, Visibility::Private);
}

/// AC-18 for a delete of a group: what removing every member, its role and
/// its rules would need.
#[tokio::test]
async fn a_group_is_deleted_only_by_who_may_take_what_it_gives() {
    let cast = cast().await;
    let hub = &cast.hub;
    let delete = async |group: &openseat_store::model::Group| {
        let row = hub.store.group(group.id).await.unwrap().unwrap();
        hub.auth
            .delete_group(&cast.manager, row.id, row.revision)
            .await
    };
    // A role beyond the actor, with no member at all.
    let admins = hub.group("admins", &[]).await;
    widen(hub, &admins).await;
    let error = delete(&admins).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RoleNotHeld, "{error}");
    // A rule in a space where the actor holds nothing.
    let owner = hub.user("owner", ServerRole::Publisher).await;
    let space = hub.space("sales", &owner, Visibility::Private).await;
    let ruled = hub.group("ruled", &[]).await;
    hub.grant(&space, RulePrincipal::Group(ruled.id), SpaceRole::Owner)
        .await;
    let error = delete(&ruled).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RoleNotHeld, "{error}");
    // A member who holds more than the actor.
    let wider = hub.group("wider", &[&cast.admin.user]).await;
    let error = delete(&wider).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::RoleTargetExceeds, "{error}");
    for group in [&admins, &ruled, &wider] {
        assert!(hub.store.group(group.id).await.unwrap().is_some());
    }
    // A group that gives nothing beyond the actor.
    let member = hub.user("member", ServerRole::Viewer).await;
    let plain = hub.group("plain", &[&member]).await;
    delete(&plain).await.unwrap();
}

/// A group made with a role: each member is held to what adding one later
/// is held to.
#[tokio::test]
async fn a_group_made_with_a_role_takes_only_members_the_actor_may_add() {
    let cast = cast().await;
    let hub = &cast.hub;
    let member = hub.user("member", ServerRole::Viewer).await;
    let make = |name: &'static str, members: Vec<UserId>| {
        let (auth, manager) = (&hub.auth, &cast.manager);
        async move {
            auth.create_group_with_role(manager, name, &members, Some("account-manager"))
                .await
        }
    };
    let error = make("helpers", vec![member.id, cast.admin.user.id])
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RoleTargetExceeds, "{error}");
    assert_eq!(hub.store.group_by_name("helpers").await.unwrap(), None);
    make("helpers", vec![member.id]).await.unwrap();
}

/// The old role's name is looked up for the event only: a lookup that
/// fails after the write leaves the change answered, its event recorded
/// and the roles loaded.
#[tokio::test]
async fn a_name_that_cannot_be_read_after_the_write_does_not_lose_the_change() {
    let cast = cast().await;
    let hub = &cast.hub;
    let group = hub.group("team", &[]).await;
    let held = hub
        .auth
        .set_group_role(&cast.admin, group.id, group.revision, Some("publisher"))
        .await
        .unwrap();
    let (auth, store) = hub.faulty().await;
    let admin = hub.principal(&cast.admin.user).await;
    // The role alone.
    store.arm("role", 1);
    let changed = auth
        .set_group_role(&admin, group.id, held.revision, Some("viewer"))
        .await
        .unwrap();
    assert_eq!(store.fired("role"), 1);
    assert_eq!(hub.events.count("group.role_changed"), 2);
    assert_eq!(
        hub.events.details("group.role_changed")[1],
        serde_json::json!({
            "group": "team",
            "role_old": { "key": "publisher", "name": null },
            "role_new": { "key": "viewer", "name": "viewer" },
        })
    );
    // With the members, in one write.
    store.arm("role", 1);
    auth.update_group_with_role(
        &admin,
        group.id,
        changed.revision,
        "team",
        &[admin.user.id],
        Some(Some("publisher")),
    )
    .await
    .unwrap();
    assert_eq!(store.fired("role"), 2);
    assert_eq!(hub.events.count("group.role_changed"), 3);
    assert_eq!(
        auth.roles().unwrap().revision(),
        hub.store.access_revision().await.unwrap()
    );
}

/// A group made with no role: each member is held to what adding one later
/// is held to, or the actor could neither remove the member nor delete the
/// group again.
#[tokio::test]
async fn a_group_made_without_a_role_takes_only_members_the_actor_may_add() {
    let cast = cast().await;
    let hub = &cast.hub;
    let member = hub.user("member", ServerRole::Viewer).await;
    let members = [member.id, cast.admin.user.id];
    for with_role in [false, true] {
        let error = if with_role {
            hub.auth
                .create_group_with_role(&cast.manager, "helpers", &members, None)
                .await
        } else {
            hub.auth
                .create_group(&cast.manager, "helpers", &members)
                .await
        }
        .unwrap_err();
        assert_eq!(error.code, ErrorCode::RoleTargetExceeds, "{error}");
        assert_eq!(hub.store.group_by_name("helpers").await.unwrap(), None);
    }
    hub.auth
        .create_group(&cast.manager, "helpers", &[member.id])
        .await
        .unwrap();
}

/// A role written is recorded also where the roles cannot be loaded after
/// the write: the call answers the failure, and the event is there.
#[tokio::test]
async fn a_role_written_is_recorded_when_the_roles_cannot_be_loaded() {
    let cast = cast().await;
    let hub = &cast.hub;
    let (auth, store) = hub.faulty().await;
    let admin = hub.principal(&cast.admin.user).await;
    let before = |kind: &str| hub.events.count(kind);
    let (created, updated, deleted) = (
        before("role.created"),
        before("role.updated"),
        before("role.deleted"),
    );

    store.arm("list_roles", 1);
    let error = auth
        .create_role(&admin, server_role("ops", &["server.status.read"]))
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageDatabaseUnavailable, "{error}");
    assert_eq!(store.fired("list_roles"), 1);
    assert_eq!(hub.events.count("role.created"), created + 1);

    let change = RoleChange {
        description: Some("new".to_owned()),
        ..RoleChange::default()
    };
    store.arm("list_roles", 1);
    let revision = role_revision(hub, "ops").await;
    auth.update_role(&admin, RoleKind::Server, "ops", revision, change)
        .await
        .unwrap_err();
    assert_eq!(store.fired("list_roles"), 2);
    assert_eq!(hub.events.count("role.updated"), updated + 1);

    store.arm("list_roles", 1);
    auth.delete_role(&admin, RoleKind::Server, "ops", None, None)
        .await
        .unwrap_err();
    assert_eq!(store.fired("list_roles"), 3);
    assert_eq!(hub.events.count("role.deleted"), deleted + 1);
}

/// The holders are read for the event only: a read that fails after the
/// write leaves the change answered and its event recorded.
#[tokio::test]
async fn holders_that_cannot_be_read_after_the_write_do_not_lose_the_event() {
    let cast = cast().await;
    let hub = &cast.hub;
    let (auth, store) = hub.faulty().await;
    let admin = hub.principal(&cast.admin.user).await;
    let updated = hub.events.count("role.updated");
    let change = RoleChange {
        description: Some("new".to_owned()),
        ..RoleChange::default()
    };
    let revision = role_revision(hub, "account-manager").await;
    store.arm("role_use", 1);
    auth.update_role(
        &admin,
        RoleKind::Server,
        "account-manager",
        revision,
        change,
    )
    .await
    .unwrap();
    assert_eq!(store.fired("role_use"), 1);
    assert_eq!(hub.events.count("role.updated"), updated + 1);
    assert!(hub.events.details("role.updated")[updated]["holders"].is_null());
}

async fn role_revision(hub: &Hub, name: &str) -> i64 {
    hub.store
        .role_by_name(RoleKind::Server, name)
        .await
        .unwrap()
        .unwrap()
        .revision
}

/// The space, its rules and its content sessions are one write: a failure
/// at the rules leaves visibility, rules and revision as they were.
#[tokio::test]
async fn a_failure_at_the_rules_write_leaves_the_access_of_a_space_unchanged() {
    let cast = cast().await;
    let hub = &cast.hub;
    let role = hub
        .auth
        .create_role(
            &cast.admin,
            NewRole {
                kind: RoleKind::Space,
                name: "log-reader".to_owned(),
                description: String::new(),
                permissions: vec!["space.open".to_owned()],
                reach: None,
                every_space: None,
            },
        )
        .await
        .unwrap();
    let owner = hub.user("pub-owner", ServerRole::Publisher).await;
    let other = hub.user("vwr", ServerRole::Viewer).await;
    let space = hub.space("sales", &owner, Visibility::Private).await;
    hub.grant(&space, RulePrincipal::User(other.id), SpaceRole::Viewer)
        .await;
    let actor = hub.principal(&owner).await;
    let rules_before = hub.store.list_access_rules(space.id).await.unwrap();
    // The role goes while this node still holds it in its snapshot: the
    // write of the rule that names it fails.
    hub.store
        .delete_role(RoleKind::Space, &role.key, role.revision, None, 0)
        .await
        .unwrap();
    let events = hub.events.count("access.changed");
    let rules = [(
        RulePrincipal::User(other.id),
        SpaceRole::parse(&role.key).unwrap(),
    )];
    hub.auth
        .set_access(
            &actor,
            space.id,
            space.revision,
            Visibility::AllUsers,
            &rules,
        )
        .await
        .unwrap_err();
    let now = hub.store.space(space.id).await.unwrap().unwrap();
    assert_eq!(
        (now.visibility, now.revision),
        (Visibility::Private, space.revision)
    );
    assert_eq!(
        hub.store.list_access_rules(space.id).await.unwrap(),
        rules_before
    );
    assert_eq!(hub.events.count("access.changed"), events);
}

/// Gives the space to a new galaxy, and binds the rule of `principal` to it.
async fn to_a_galaxy(hub: &Hub, space: &Space, principal: RulePrincipal) {
    testing_galaxies::add_newer_schema(&hub.store)
        .await
        .unwrap();
    let galaxy = GalaxyId::new();
    testing_galaxies::insert_galaxy(&hub.store, galaxy, "analytics")
        .await
        .unwrap();
    testing_galaxies::give_to_galaxy(&hub.store, space.id, galaxy)
        .await
        .unwrap();
    testing_galaxies::bind_rule(&hub.store, space.id, principal)
        .await
        .unwrap();
}

/// AC-45: a rule bound to a galaxy counts for the account that is acted on,
/// also while the account is not a member. It gives nothing then, and all of
/// it again when the account is back in the galaxy.
#[tokio::test]
async fn an_account_with_a_bound_rule_is_no_ones_to_take_over() {
    let cast = cast().await;
    let hub = &cast.hub;
    let owner = hub.user("pub-owner", ServerRole::Publisher).await;
    let member = hub.user("gmem", ServerRole::Viewer).await;
    let by_group = hub.user("of-team", ServerRole::Viewer).await;
    let plain = hub.user("vwr", ServerRole::Viewer).await;
    let team = hub.group("team", &[&by_group]).await;
    let space = hub.space("ingest", &owner, Visibility::Private).await;
    let own = cast.manager.user.id;
    let (to_member, to_team, to_manager) = (
        RulePrincipal::User(member.id),
        RulePrincipal::Group(team.id),
        RulePrincipal::User(own),
    );
    for principal in [to_member, to_team, to_manager] {
        hub.grant(&space, principal, SpaceRole::Collaborator).await;
    }
    to_a_galaxy(hub, &space, to_member).await;
    for principal in [to_team, to_manager] {
        testing_galaxies::bind_rule(&hub.store, space.id, principal)
            .await
            .unwrap();
    }
    for (user, refused) in [(&member, true), (&by_group, true), (&plain, false)] {
        let row = hub.store.user(user.id).await.unwrap().unwrap();
        let answer = hub
            .auth
            .reset_password(&cast.manager, row.id, row.revision)
            .await;
        match answer {
            Ok(_) => assert!(!refused, "{} was taken over", user.name),
            Err(error) => {
                assert!(refused, "{}: {error}", user.name);
                assert_eq!(error.code, ErrorCode::RoleTargetExceeds, "{error}");
                let kept = hub.store.user(user.id).await.unwrap().unwrap();
                assert_eq!(kept.password_hash, row.password_hash);
            }
        }
    }
    // The same for an identity linked to it. (A token for another account is
    // made by an administrator alone, who holds what every space gives.)
    for (user, code) in [
        // The provider is not configured, and that is asked after the account.
        (&plain, ErrorCode::RequestInvalid),
        (&member, ErrorCode::RoleTargetExceeds),
        (&by_group, ErrorCode::RoleTargetExceeds),
    ] {
        let linked = hub
            .auth
            .link_identity(&cast.manager, user.id, "company", "s-1", false)
            .await;
        assert_eq!(linked.unwrap_err().code, code, "{}", user.name);
    }
    // The same rule on the manager's own account keeps it from nothing.
    let linked = hub
        .auth
        .link_identity(&cast.manager, own, "company", "s-2", false)
        .await;
    let unlinked = hub
        .auth
        .unlink_identity(&cast.manager, own, IdentityId::new())
        .await;
    let row = hub.store.user(own).await.unwrap().unwrap();
    let reset = hub
        .auth
        .reset_password(&cast.manager, own, row.revision)
        .await;
    let codes = [linked.err(), unlinked.err(), reset.err()].map(|e| e.map(|e| e.code));
    assert_eq!(codes, [Some(ErrorCode::RequestInvalid), None, None]);
    // The account itself holds nothing by the rule, and an administrator,
    // who holds every space, may act on it.
    assert!(
        hub.auth
            .holdings(member.id)
            .await
            .unwrap()
            .spaces
            .is_empty()
    );
    let row = hub.store.user(member.id).await.unwrap().unwrap();
    hub.auth
        .reset_password(&cast.admin, row.id, row.revision)
        .await
        .unwrap();
}

/// AC-50: a rule bound to a galaxy that names a group is given by adding an
/// account to the group, and taken by removing one or deleting the group.
#[tokio::test]
async fn a_group_of_a_bound_rule_is_changed_only_by_who_may_give_the_rule() {
    let cast = cast().await;
    let hub = &cast.hub;
    let owner = hub.user("pub-owner", ServerRole::Publisher).await;
    let inside = hub.user("inside", ServerRole::Viewer).await;
    let outside = hub.user("outside", ServerRole::Viewer).await;
    let space = hub.space("ingest", &owner, Visibility::Private).await;
    let team = hub.group("team", &[&inside]).await;
    let principal = RulePrincipal::Group(team.id);
    hub.grant(&space, principal, SpaceRole::Viewer).await;
    to_a_galaxy(hub, &space, principal).await;
    for members in [vec![inside.id, outside.id], vec![]] {
        let row = hub.store.group(team.id).await.unwrap().unwrap();
        let error = hub
            .auth
            .update_group(&cast.manager, row.id, row.revision, "team", &members)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::RoleNotHeld, "{error}");
    }
    let row = hub.store.group(team.id).await.unwrap().unwrap();
    let error = hub
        .auth
        .delete_group(&cast.manager, row.id, row.revision)
        .await
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RoleNotHeld, "{error}");
    let members = hub.store.list_group_members(team.id).await.unwrap();
    assert_eq!(
        members.iter().map(|m| m.id).collect::<Vec<_>>(),
        [inside.id]
    );
    assert_eq!(
        hub.store.list_access_rules(space.id).await.unwrap().len(),
        1
    );
}

/// DL-4: the access of a space is not written here when no account owns the
/// space, or when one of its rules is bound to a galaxy.
#[tokio::test]
async fn set_access_leaves_a_galaxys_space_to_a_newer_release() {
    let cast = cast().await;
    let hub = &cast.hub;
    let owner = hub.user("pub-owner", ServerRole::Publisher).await;
    let member = hub.user("gmem", ServerRole::Publisher).await;
    let principal = RulePrincipal::User(member.id);
    let set = async |actor: &Principal, space: &Space, revision: i64| {
        hub.auth
            .set_access(actor, space.id, revision, Visibility::Public, &[])
            .await
    };
    let ingest = hub.space("ingest", &owner, Visibility::Private).await;
    hub.grant(&ingest, principal, SpaceRole::Viewer).await;
    to_a_galaxy(hub, &ingest, principal).await;
    // An account's space with a bound rule, as no release writes one.
    let sales = hub.space("sales", &owner, Visibility::Private).await;
    hub.grant(&sales, principal, SpaceRole::Viewer).await;
    testing_galaxies::bind_rule(&hub.store, sales.id, principal)
        .await
        .unwrap();
    // No owner at all, and no rule.
    let odd = hub.space("odd", &owner, Visibility::Private).await;
    testing_galaxies::write_owners(&hub.store, odd.id, None, None)
        .await
        .unwrap();
    for space in [&ingest, &sales, &odd] {
        let before = hub.store.space(space.id).await.unwrap().unwrap();
        let rules = hub.store.list_access_rules(space.id).await.unwrap();
        // Whatever the revision: the answer is not one to try again on.
        for revision in [before.revision, before.revision + 1] {
            let error = set(&cast.admin, space, revision).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::NodeSpaceElsewhere, "{error}");
            // The message is true of the space: `sales` has an owner here.
            let of_the_rule = space.id == sales.id;
            assert_eq!(
                error.message.contains("belongs to no account"),
                !of_the_rule
            );
            assert_eq!(error.message.contains("bound to a galaxy"), of_the_rule);
        }
        // Who may not change the access learns nothing of the owner.
        let error = set(&cast.manager, space, before.revision)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::AuthForbidden, "{error}");
        let after = hub.store.space(space.id).await.unwrap().unwrap();
        assert_eq!(after, before);
        assert_eq!(hub.store.list_access_rules(space.id).await.unwrap(), rules);
    }
    assert_eq!(hub.events.count("access.changed"), 0);
    // Without a bound rule and with an owner it is written.
    let plain = hub.space("plain", &owner, Visibility::Private).await;
    set(&cast.admin, &plain, plain.revision).await.unwrap();
}

/// GX-16: a stored rule that is bound to a galaxy gives nothing to an account
/// that is not a member, however it is asked: the permissions now, the list of spaces,
/// whether a user may open the space, and the mail lists. The same rule gave
/// all of it before it was bound.
#[tokio::test]
async fn a_stored_rule_gives_nothing_once_it_is_bound() {
    let hub = hub().await;
    let owner = hub.user("pub-owner", ServerRole::Publisher).await;
    let direct = hub.user("gmem", ServerRole::Publisher).await;
    let by_team = hub.user("of-team", ServerRole::Publisher).await;
    let team = hub.group("team", &[&by_team]).await;
    let mut people = Vec::new();
    for user in [&direct, &by_team] {
        let row = hub.store.user(user.id).await.unwrap().unwrap();
        let mut with_mail = row.clone();
        with_mail.email = Some(format!("{}@example.org", user.name));
        with_mail.email_verified = true;
        hub.store.update_user(&with_mail).await.unwrap();
        people.push(hub.principal(&with_mail).await);
    }
    let space = hub.space("ingest", &owner, Visibility::Private).await;
    let rules = [
        RulePrincipal::User(direct.id),
        RulePrincipal::Group(team.id),
    ];
    for principal in rules {
        hub.grant(&space, principal, SpaceRole::Collaborator).await;
    }
    let recipients = StoreRecipients::new(Arc::new(hub.store.clone()));
    let given = async || {
        let row = hub.store.space(space.id).await.unwrap().unwrap();
        let stored = hub.store.list_access_rules(space.id).await.unwrap();
        assert_eq!(stored.len(), rules.len());
        let mut given = Vec::new();
        for person in &people {
            let subject = person.subject();
            let held = access::space_permissions(&subject, &SpaceAccess::of(&row, &stored));
            let listed = visible_spaces(Who::User(&subject), [(&row, stored.as_slice())]);
            let opens = hub.auth.cache().user_may_open(person.user.id, space.id);
            given.push((held.is_empty(), listed.len(), opens.await));
        }
        let mut mailed = Vec::new();
        for role in [MailRole::Collaborators, MailRole::Viewers] {
            mailed.push(recipients.resolve(space.id, role).await.unwrap().len());
        }
        (given, mailed)
    };
    let all = (vec![(false, 1, Some(true)); 2], vec![2, 0]);
    assert_eq!(given().await, all);

    to_a_galaxy(&hub, &space, rules[0]).await;
    let half = (
        vec![(true, 0, Some(false)), (false, 1, Some(true))],
        vec![1, 0],
    );
    assert_eq!(given().await, half);
    testing_galaxies::bind_rule(&hub.store, space.id, rules[1])
        .await
        .unwrap();
    let nothing = (vec![(true, 0, Some(false)); 2], vec![0, 0]);
    assert_eq!(given().await, nothing);
}

/// AC-45: the actor who signs in as an account can give it a server role of
/// the actor's own reach, so a rule that the account's reach holds back
/// counts, as does a space it owns. It does not for an actor who cannot give
/// a wider reach than the account has.
#[tokio::test]
async fn what_a_targets_reach_holds_back_in_a_space_counts() {
    let cast = cast().await;
    let hub = &cast.hub;
    let maker = hub.user("maker", ServerRole::Publisher).await;
    let of_rule = hub.user("of-rule", ServerRole::Viewer).await;
    let of_space = hub.user("of-space", ServerRole::Viewer).await;
    let sales = hub.space("sales", &maker, Visibility::Private).await;
    let costs = hub.space("costs", &of_space, Visibility::Private).await;
    let by = |user: &User| openseat_store::model::Principal::User(user.id);
    let new = NewRole {
        reach: Some("*".to_owned()),
        ..server_role("far-manager", &["server.users.manage"])
    };
    let made = hub.auth.create_role(&cast.admin, new).await.unwrap();
    let far = ServerRole::parse(&made.key).unwrap();
    let manager = hub.principal(&hub.user("far", far).await).await;
    // Both managers open both spaces, by their rules, and no more.
    for space in [&sales, &costs] {
        for user in [&manager.user, &cast.manager.user] {
            hub.grant(space, by(user), SpaceRole::Viewer).await;
        }
    }
    hub.grant(&sales, by(&of_rule), SpaceRole::Owner).await;
    for target in [&of_rule, &of_space] {
        let row = hub.store.user(target.id).await.unwrap().unwrap();
        // The manager of `cast` has the reach `viewer`.
        let narrow =
            hub.auth
                .require_target_within(&cast.manager, row.id, &row.name, Act::Identity, "test");
        narrow.await.unwrap();
        let answer = hub
            .auth
            .reset_password(&manager, row.id, row.revision)
            .await;
        let error = answer.map(|_| ()).unwrap_err();
        assert_eq!(error.code, ErrorCode::RoleTargetExceeds, "{error}");
        assert!(error.message.contains("space.delete"), "{error}");
        hub.auth
            .reset_password(&cast.admin, row.id, row.revision)
            .await
            .unwrap();
    }
}
