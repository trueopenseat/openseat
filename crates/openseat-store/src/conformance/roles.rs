//! The roles of the database (migration 39; AC2): how the store reads them,
//! and, for a role this release cannot read in full, what it keeps.
//!
//! The cases that write a role key by raw SQL take a [`HubStore`] and need
//! the feature `testing`.

use super::{T0, group, token};
use crate::model::{
    AccessRule, GroupWrite, GroupWritten, MAX_ROLES_PER_KIND, Principal, RolePerms, RoleRow,
    RoleUse, SpaceRole, Token, User,
};
use crate::repo::{GroupRepo, RoleRepo, Store, StoreError};
use openseat_types::id::{GroupId, UserId};
use openseat_types::permissions::{Perm, PermSet, Reach, RoleKind, SEEDED};
use openseat_types::project::Visibility;

/// A custom space role.
pub const K2: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a62";
/// A custom server role.
pub const K4: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a64";

/// A role that is not locked and not seeded, as a request would make it.
/// A server role reaches the space role `viewer`.
pub fn custom(kind: RoleKind, key: &str, name: &str, perms: &[Perm]) -> RoleRow {
    RoleRow {
        kind,
        key: key.to_owned(),
        name: name.to_owned(),
        description: String::new(),
        permissions: RolePerms::Set(PermSet::of(perms)),
        reach: (kind == RoleKind::Server).then(|| "viewer".to_owned()),
        every_space: None,
        space_role: None,
        locked: false,
        seeded: false,
        revision: 0,
        created_at: T0,
        updated_at: T0,
    }
}

/// The key of the `n`th role of a crowd of them.
pub fn crowd_key(n: usize) -> String {
    format!("0193e9a2-7c41-7d3e-9b8a-4f2c1d0f{n:04x}")
}

/// The seeded server and space roles read as the six sets of the design,
/// and nothing holds them yet. The galaxy roles are listed first; what they
/// hold is tested by `the_seeded_galaxy_roles_are_the_catalogues`.
pub async fn the_six_seeded_roles_read_as_the_seeded_sets<S: Store>(store: &S) {
    for r in SEEDED.iter().filter(|r| r.kind != RoleKind::Galaxy) {
        let row = store.role(r.kind, r.key).await.unwrap().unwrap();
        assert_eq!(row.name, r.key);
        assert_eq!(
            row.permissions.set(r.kind),
            r.perms,
            "{:?} {}",
            r.kind,
            r.key
        );
        assert_eq!(row.permissions == RolePerms::All, r.locked);
        assert_eq!(
            row.reach.as_deref(),
            r.reach.map(|x| match x {
                Reach::All => "*",
                Reach::Role(key) => key,
            })
        );
        assert_eq!(row.every_space.as_deref(), r.every_space);
        assert_eq!(
            (row.locked, row.seeded, row.revision),
            (r.locked, true, 1),
            "{:?} {}",
            r.kind,
            r.key
        );
        let by_name = store.role_by_name(r.kind, r.key).await.unwrap().unwrap();
        assert_eq!(by_name, row);
    }
    let listed: Vec<(RoleKind, String)> = store
        .list_roles()
        .await
        .unwrap()
        .iter()
        .map(|r| (r.kind, r.name.clone()))
        .collect();
    let want = [
        (RoleKind::Galaxy, "admin"),
        (RoleKind::Galaxy, "member"),
        (RoleKind::Galaxy, "owner"),
        (RoleKind::Galaxy, "publisher"),
        (RoleKind::Server, "admin"),
        (RoleKind::Server, "publisher"),
        (RoleKind::Server, "viewer"),
        (RoleKind::Space, "collaborator"),
        (RoleKind::Space, "owner"),
        (RoleKind::Space, "viewer"),
    ];
    assert_eq!(listed, want.map(|(kind, name)| (kind, name.to_owned())));
    assert_eq!(store.role(RoleKind::Space, "nothing").await.unwrap(), None);
    assert_eq!(store.access_revision().await.unwrap(), 2);
    // Nothing holds a role yet. The seeded server roles name the seeded
    // space roles: `viewer` gives `viewer` its reach, and `admin` gives
    // `owner` in every space. So do the galaxy roles, by the space role
    // they give.
    assert_eq!(
        store.role_use(RoleKind::Space, "viewer").await.unwrap(),
        RoleUse {
            named_by: vec![
                (RoleKind::Galaxy, "member".to_owned()),
                (RoleKind::Galaxy, "publisher".to_owned()),
                (RoleKind::Server, "viewer".to_owned()),
            ],
            ..RoleUse::default()
        }
    );
    assert_eq!(
        store.role_use(RoleKind::Space, "owner").await.unwrap(),
        RoleUse {
            named_by: vec![
                (RoleKind::Galaxy, "admin".to_owned()),
                (RoleKind::Galaxy, "owner".to_owned()),
                (RoleKind::Server, "admin".to_owned()),
            ],
            ..RoleUse::default()
        }
    );
    assert_eq!(
        store.role_use(RoleKind::Server, "viewer").await.unwrap(),
        RoleUse::default()
    );
}

/// A role is made, changed and deleted, and each write moves the access
/// revision once.
pub async fn a_role_is_made_changed_and_deleted_and_each_write_moves_the_access_revision_once<
    S: Store,
>(
    store: &S,
) {
    use Perm::{SpaceLogsRead, SpaceOpen};
    let made = store
        .insert_role(&custom(
            RoleKind::Space,
            K2,
            "log-reader",
            &[SpaceOpen, SpaceLogsRead],
        ))
        .await
        .unwrap();
    assert_eq!((made.revision, made.access_revision), (1, 3));
    let mut r = store.role(RoleKind::Space, K2).await.unwrap().unwrap();
    assert_eq!(
        r.permissions,
        RolePerms::Set(PermSet::of(&[SpaceOpen, SpaceLogsRead]))
    );
    assert_eq!((r.locked, r.seeded, r.revision), (false, false, 1));
    r.name = "auditor".into();
    r.permissions = RolePerms::Set(PermSet::of(&[SpaceOpen]));
    let w = store.update_role(&r).await.unwrap();
    assert_eq!((w.revision, w.access_revision), (r.revision + 1, 4));
    assert_eq!(store.update_role(&r).await, Err(StoreError::Conflict));
    assert_eq!(store.access_revision().await.unwrap(), 4);
    let read = store.role(RoleKind::Space, K2).await.unwrap().unwrap();
    assert_eq!((read.name.as_str(), read.revision), ("auditor", 2));
    // A wrong revision deletes nothing.
    assert_eq!(
        store.delete_role(RoleKind::Space, K2, 1, None, T0).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .delete_role(RoleKind::Space, K2, w.revision, None, T0)
            .await
            .map(|d| d.access_revision),
        Ok(5)
    );
    assert_eq!(store.role(RoleKind::Space, K2).await.unwrap(), None);
    // Already gone: nothing moves.
    assert_eq!(
        store
            .delete_role(RoleKind::Space, K2, 1, None, T0)
            .await
            .map(|d| d.access_revision),
        Ok(5)
    );
    assert_eq!(store.access_revision().await.unwrap(), 5);
}

/// A kind holds sixty-four roles at most.
pub async fn a_kind_holds_sixty_four_roles_at_most<S: Store>(store: &S) {
    // Three space roles are seeded.
    for n in 0..MAX_ROLES_PER_KIND - 3 {
        let key = crowd_key(n);
        store
            .insert_role(&custom(
                RoleKind::Space,
                &key,
                &format!("crowd-{n}"),
                &[Perm::SpaceOpen],
            ))
            .await
            .unwrap();
    }
    let before = store.access_revision().await.unwrap();
    assert_eq!(
        store
            .insert_role(&custom(
                RoleKind::Space,
                K2,
                "one-too-many",
                &[Perm::SpaceOpen]
            ))
            .await,
        Err(StoreError::TooMany)
    );
    assert_eq!(store.access_revision().await.unwrap(), before);
    assert_eq!(
        store
            .list_roles()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.kind == RoleKind::Space)
            .count(),
        MAX_ROLES_PER_KIND
    );
    // The other kind has room of its own.
    store
        .insert_role(&custom(RoleKind::Server, K4, "one-more", &[]))
        .await
        .unwrap();
}

/// A name is unique within a kind, and may be used by the other kind.
pub async fn names_are_unique_within_a_kind<S: Store>(store: &S) {
    store
        .insert_role(&custom(RoleKind::Space, K2, "auditor", &[Perm::SpaceOpen]))
        .await
        .unwrap();
    store
        .insert_role(&custom(RoleKind::Server, K4, "auditor", &[]))
        .await
        .unwrap();
    let second = crowd_key(1);
    assert_eq!(
        store
            .insert_role(&custom(
                RoleKind::Space,
                &second,
                "auditor",
                &[Perm::SpaceOpen]
            ))
            .await,
        Err(StoreError::NameTaken)
    );
    // The same key twice is a conflict, not a name taken.
    assert_eq!(
        store
            .insert_role(&custom(RoleKind::Space, K2, "another", &[Perm::SpaceOpen]))
            .await,
        Err(StoreError::Conflict)
    );
    store
        .insert_role(&custom(
            RoleKind::Space,
            &second,
            "other",
            &[Perm::SpaceOpen],
        ))
        .await
        .unwrap();
    let mut other = store.role(RoleKind::Space, &second).await.unwrap().unwrap();
    other.name = "collaborator".into();
    assert_eq!(store.update_role(&other).await, Err(StoreError::NameTaken));
    // Its own name is not taken by itself.
    other.name = "other".into();
    other.description = "now described".into();
    store.update_role(&other).await.unwrap();
}

/// A locked or seeded role keeps what the design fixes.
pub async fn a_locked_or_seeded_role_keeps_what_the_design_fixes<S: Store>(store: &S) {
    for (kind, key) in [(RoleKind::Server, "admin"), (RoleKind::Space, "owner")] {
        let mut row = store.role(kind, key).await.unwrap().unwrap();
        row.description = "changed".into();
        assert!(
            matches!(store.update_role(&row).await, Err(StoreError::Invalid(_))),
            "{key}"
        );
    }
    for (kind, key) in [
        (RoleKind::Space, "owner"),
        (RoleKind::Space, "viewer"),
        (RoleKind::Space, "collaborator"),
        (RoleKind::Server, "admin"),
        (RoleKind::Server, "publisher"),
    ] {
        let revision = store.role(kind, key).await.unwrap().unwrap().revision;
        assert!(
            matches!(
                store.delete_role(kind, key, revision, None, T0).await,
                Err(StoreError::Invalid(_))
            ),
            "{key}"
        );
    }
    let mut collaborator = store
        .role(RoleKind::Space, "collaborator")
        .await
        .unwrap()
        .unwrap();
    let original = collaborator.clone();
    collaborator.name = "worker".into();
    assert!(matches!(
        store.update_role(&collaborator).await,
        Err(StoreError::Invalid(_))
    ));
    collaborator.name = "collaborator".into();
    collaborator.seeded = false;
    assert!(matches!(
        store.update_role(&collaborator).await,
        Err(StoreError::Invalid(_))
    ));
    collaborator.seeded = true;
    collaborator.permissions = RolePerms::Set(
        original
            .permissions
            .set(RoleKind::Space)
            .with(Perm::SpaceAccessRead),
    );
    let w = store.update_role(&collaborator).await.unwrap();
    assert_eq!(w.revision, 2);
    let read = store
        .role(RoleKind::Space, "collaborator")
        .await
        .unwrap()
        .unwrap();
    assert!(
        read.permissions
            .set(RoleKind::Space)
            .contains(Perm::SpaceAccessRead)
    );
    assert!(read.seeded);
    // Only the migration seeds or locks a role.
    for (locked, seeded) in [(true, false), (false, true)] {
        let mut made = custom(RoleKind::Space, K2, "sealed", &[Perm::SpaceOpen]);
        made.locked = locked;
        made.seeded = seeded;
        assert!(matches!(
            store.insert_role(&made).await,
            Err(StoreError::Invalid(_))
        ));
    }
    assert_eq!(store.role(RoleKind::Space, K2).await.unwrap(), None);
}

/// A reach and an every-space role name roles that exist, and hold them
/// back from being deleted.
pub async fn references_between_roles_must_exist_and_hold_them_back<S: Store>(store: &S) {
    let mut server = custom(RoleKind::Server, K4, "reviewer", &[]);
    server.reach = Some(K2.to_owned());
    assert_eq!(store.insert_role(&server).await, Err(StoreError::InUse));
    store
        .insert_role(&custom(
            RoleKind::Space,
            K2,
            "log-reader",
            &[Perm::SpaceOpen],
        ))
        .await
        .unwrap();
    server.every_space = Some(K2.to_owned());
    store.insert_role(&server).await.unwrap();
    let used = store.role_use(RoleKind::Space, K2).await.unwrap();
    assert_eq!(used.named_by, [(RoleKind::Server, K4.to_owned())]);
    let revision = store
        .role(RoleKind::Space, K2)
        .await
        .unwrap()
        .unwrap()
        .revision;
    assert_eq!(
        store
            .delete_role(RoleKind::Space, K2, revision, None, T0)
            .await,
        Err(StoreError::InUse)
    );
    // Not even with a replacement: the role that names it must change first.
    assert_eq!(
        store
            .delete_role(RoleKind::Space, K2, revision, Some("viewer"), T0)
            .await,
        Err(StoreError::InUse)
    );
    // A change that points at a role that is not there is refused.
    let mut stored = store.role(RoleKind::Server, K4).await.unwrap().unwrap();
    stored.every_space = Some("0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5aff".to_owned());
    assert_eq!(store.update_role(&stored).await, Err(StoreError::InUse));
    // A space role has no reach.
    let mut space = custom(
        RoleKind::Space,
        &crowd_key(5),
        "reaching",
        &[Perm::SpaceOpen],
    );
    space.reach = Some("*".to_owned());
    assert!(matches!(
        store.insert_role(&space).await,
        Err(StoreError::Invalid(_))
    ));
    // Once nothing names it, it goes.
    stored.every_space = None;
    stored.reach = Some("*".to_owned());
    store.update_role(&stored).await.unwrap();
    assert_eq!(
        store
            .delete_role(RoleKind::Space, K2, revision, None, T0)
            .await
            .map(|_| ()),
        Ok(())
    );
}

/// A role has the shape of the design: no `*` unless locked, a server role
/// has a reach, and its permissions are of its own kind. Refused on an
/// insert and on an update.
pub async fn a_role_has_the_shape_of_the_design<S: Store>(store: &S) {
    let invalid = |r: Result<_, StoreError>| matches!(r, Err(StoreError::Invalid(_)));
    // `*` is what a locked role holds.
    let mut all = custom(RoleKind::Space, K2, "everything", &[]);
    all.permissions = RolePerms::All;
    assert!(invalid(store.insert_role(&all).await));
    let mut publisher = store
        .role(RoleKind::Server, "publisher")
        .await
        .unwrap()
        .unwrap();
    publisher.permissions = RolePerms::All;
    assert!(invalid(store.update_role(&publisher).await));
    // A server role has a reach.
    let mut no_reach = custom(RoleKind::Server, K4, "reachless", &[Perm::ServerUsersRead]);
    no_reach.reach = None;
    assert!(invalid(store.insert_role(&no_reach).await));
    publisher.permissions = RolePerms::Set(PermSet::of(&[Perm::ServerUsersRead]));
    publisher.reach = None;
    assert!(invalid(store.update_role(&publisher).await));
    // Permissions of the other kind.
    let space_perm_on_server = custom(RoleKind::Server, K4, "mixed", &[Perm::SpaceOpen]);
    assert!(invalid(store.insert_role(&space_perm_on_server).await));
    let server_perm_on_space = custom(RoleKind::Space, K2, "mixed", &[Perm::ServerUsersRead]);
    assert!(invalid(store.insert_role(&server_perm_on_space).await));
    publisher.reach = Some("viewer".to_owned());
    publisher.permissions = RolePerms::Set(PermSet::of(&[Perm::SpaceOpen]));
    assert!(invalid(store.update_role(&publisher).await));
    // GX1: B3 writes galaxy roles; until then none is written, and no other
    // role takes a space role.
    let galaxy = custom(RoleKind::Galaxy, K2, "steward", &[Perm::GalaxyOpen]);
    assert!(invalid(store.insert_role(&galaxy).await));
    for kind in [RoleKind::Server, RoleKind::Space] {
        let mut gives = custom(kind, K2, "gives", &[]);
        gives.space_role = Some("viewer".to_owned());
        assert!(invalid(store.insert_role(&gives).await), "{kind:?}");
    }
    // Nothing was written, and a role of the right shape still is.
    assert_eq!(store.list_roles().await.unwrap().len(), 10);
    let mut ok = custom(RoleKind::Space, K2, "reader", &[Perm::SpaceOpen]);
    ok.permissions = RolePerms::Set(PermSet::of(&[Perm::SpaceOpen, Perm::SpaceLogsRead]));
    store.insert_role(&ok).await.unwrap();
}

/// A group holds one server role, given on the revisions read.
pub async fn a_group_holds_one_server_role_given_on_the_revisions_read<S: Store>(store: &S) {
    let support = group("support");
    store.insert_group(&support).await.unwrap();
    let g = support.revision;
    let now = T0 + 1;
    let before = store.access_revision().await.unwrap();
    let w = store
        .set_group_server_role(support.id, g, Some(("publisher", 1)), now)
        .await
        .unwrap();
    assert_eq!((w.revision, w.access_revision), (g + 1, before + 1));
    assert_eq!(
        store
            .set_group_server_role(support.id, g, Some(("publisher", 1)), now)
            .await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .set_group_server_role(support.id, g + 1, Some(("publisher", 2)), now)
            .await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .set_group_server_role(support.id, g + 1, Some(("collaborator", 1)), now)
            .await,
        Err(StoreError::NotFound)
    );
    assert_eq!(
        store
            .set_group_server_role(GroupId::new(), 1, None, now)
            .await,
        Err(StoreError::NotFound)
    );
    assert_eq!(
        store.group_server_roles().await.unwrap(),
        [(support.id, "publisher".to_owned())]
    );
    assert_eq!(store.access_revision().await.unwrap(), before + 1);
    let stored = store.group(support.id).await.unwrap().unwrap();
    assert_eq!((stored.revision, stored.updated_at), (g + 1, now));
    let cleared = store
        .set_group_server_role(support.id, g + 1, None, now + 1)
        .await
        .unwrap();
    assert_eq!(
        (cleared.revision, cleared.access_revision),
        (g + 2, before + 2)
    );
    assert_eq!(store.group_server_roles().await.unwrap(), []);
    // A group that held a role moves the revision when it is deleted; one
    // that held none does not.
    store
        .set_group_server_role(support.id, g + 2, Some(("viewer", 1)), now + 2)
        .await
        .unwrap();
    let held = store.access_revision().await.unwrap();
    store.delete_group(support.id, g + 3).await.unwrap();
    assert_eq!(store.access_revision().await.unwrap(), held + 1);
    let plain = group("plain");
    store.insert_group(&plain).await.unwrap();
    store.delete_group(plain.id, plain.revision).await.unwrap();
    assert_eq!(store.access_revision().await.unwrap(), held + 1);
}

/// A group's row, members and server role are written together, or none of
/// them is.
pub async fn a_group_s_row_members_and_role_are_written_together<S: Store>(store: &S) {
    use crate::conformance::user;
    let (ada, bob) = (user("ada"), user("bob"));
    store.insert_user(&ada).await.unwrap();
    store.insert_user(&bob).await.unwrap();
    let before = store.access_revision().await.unwrap();
    let support = group("support");
    let both = [ada.id, bob.id];
    let made = GroupWrite {
        group: &support,
        create: true,
        members: Some(&both),
        role: Some(Some(("publisher", 1))),
    };
    // A role changed meanwhile, or a member that is no account: no group.
    let stale = GroupWrite {
        role: Some(Some(("publisher", 2))),
        ..made
    };
    assert_eq!(store.write_group(stale).await, Err(StoreError::Conflict));
    let strangers = [ada.id, UserId::new()];
    let strange = GroupWrite {
        members: Some(&strangers),
        ..made
    };
    assert!(store.write_group(strange).await.is_err());
    assert_eq!(store.group(support.id).await.unwrap(), None);
    assert_eq!(store.group_server_roles().await.unwrap(), []);
    assert_eq!(store.access_revision().await.unwrap(), before);

    let written = store.write_group(made).await.unwrap();
    assert_eq!(
        written,
        GroupWritten {
            revision: support.revision,
            access_revision: Some(before + 1),
        }
    );
    assert_eq!(
        store.group(support.id).await.unwrap(),
        Some(support.clone())
    );
    let members = async |s: &S| -> Vec<UserId> {
        let listed = s.list_group_members(support.id).await.unwrap();
        listed.into_iter().map(|u| u.id).collect()
    };
    assert_eq!(members(store).await, both);

    let mut renamed = support.clone();
    renamed.name = "helpers".to_owned();
    renamed.updated_at = T0 + 1;
    let only = [bob.id];
    let change = GroupWrite {
        group: &renamed,
        create: false,
        members: Some(&only),
        role: Some(None),
    };
    // A refused write leaves the name, the members and the role.
    let mut ahead = renamed.clone();
    ahead.revision += 1;
    let mut ghost = renamed.clone();
    ghost.id = GroupId::new();
    for (refused, why) in [
        (
            GroupWrite {
                group: &ahead,
                ..change
            },
            Some(StoreError::Conflict),
        ),
        (
            GroupWrite {
                group: &ghost,
                ..change
            },
            Some(StoreError::NotFound),
        ),
        (
            GroupWrite {
                role: Some(Some(("publisher", 2))),
                ..change
            },
            Some(StoreError::Conflict),
        ),
        (
            GroupWrite {
                members: Some(&strangers),
                ..change
            },
            None,
        ),
    ] {
        let answer = store.write_group(refused).await;
        match why {
            Some(why) => assert_eq!(answer, Err(why)),
            None => assert!(answer.is_err()),
        }
    }
    assert_eq!(
        store.group(support.id).await.unwrap(),
        Some(support.clone())
    );
    assert_eq!(members(store).await, both);
    assert_eq!(
        store.group_server_roles().await.unwrap(),
        [(support.id, "publisher".to_owned())]
    );
    assert_eq!(store.access_revision().await.unwrap(), before + 1);

    let written = store.write_group(change).await.unwrap();
    assert_eq!(
        written,
        GroupWritten {
            revision: support.revision + 1,
            access_revision: Some(before + 2),
        }
    );
    renamed.revision += 1;
    assert_eq!(
        store.group(support.id).await.unwrap(),
        Some(renamed.clone())
    );
    assert_eq!(members(store).await, only);
    assert_eq!(store.group_server_roles().await.unwrap(), []);

    // The row and members alone: the role stays, and no revision of access
    // moves.
    let held = store
        .set_group_server_role(support.id, renamed.revision, Some(("viewer", 1)), T0 + 2)
        .await
        .unwrap();
    renamed.revision = held.revision;
    renamed.updated_at = T0 + 3;
    let alone = GroupWrite {
        group: &renamed,
        create: false,
        members: Some(&both),
        role: None,
    };
    let written = store.write_group(alone).await.unwrap();
    assert_eq!(written.access_revision, None);
    assert_eq!(members(store).await, both);
    assert_eq!(
        store.group_server_roles().await.unwrap(),
        [(support.id, "viewer".to_owned())]
    );
    assert_eq!(store.access_revision().await.unwrap(), held.access_revision);
}

/// A custom key is given to an account and to a rule, and read back; the
/// role's use counts both.
pub async fn a_custom_key_is_given_to_an_account_and_a_rule_and_read_back<S: Store>(store: &S) {
    use crate::conformance::{space, user};
    use crate::model::{AccessRule, Principal, ServerRole, SpaceRole};
    store
        .insert_role(&custom(RoleKind::Server, K4, "auditor", &[]))
        .await
        .unwrap();
    store
        .insert_role(&custom(RoleKind::Space, K2, "log-reader", &[]))
        .await
        .unwrap();
    let (k4, k2) = (
        ServerRole::parse(K4).expect("a server key"),
        SpaceRole::parse(K2).expect("a space key"),
    );
    assert!(matches!(k4, ServerRole::Custom(_)));
    let mgr = user("mgr");
    store.insert_user(&mgr).await.unwrap();
    let mut changed = mgr.clone();
    changed.role = k4;
    store.update_user(&changed).await.unwrap();
    assert_eq!(store.user(mgr.id).await.unwrap().unwrap().role, k4);
    // An account made with the key.
    let mut made = user("made");
    made.role = k4;
    store.insert_user(&made).await.unwrap();
    assert_eq!(store.user(made.id).await.unwrap().unwrap().role, k4);
    let sales = space("sales", &mgr);
    store.insert_space(&sales).await.unwrap();
    let rule = AccessRule {
        created_at: T0,
        space_id: sales.id,
        principal: Principal::User(made.id),
        role: k2,
        galaxy_bound: false,
    };
    store.put_access_rule(&rule).await.unwrap();
    assert_eq!(store.list_access_rules(sales.id).await.unwrap(), [rule]);
    let used = store.role_use(RoleKind::Server, K4).await.unwrap();
    assert_eq!(used.users, 2);
    let used = store.role_use(RoleKind::Space, K2).await.unwrap();
    assert_eq!((used.rules, used.spaces), (1, 1));
    // Kept when a change names no role it can write.
    let mut unknown = store.user(mgr.id).await.unwrap().unwrap();
    unknown.role = ServerRole::Unknown;
    unknown.disabled = true;
    store.update_user(&unknown).await.unwrap();
    let read = store.user(mgr.id).await.unwrap().unwrap();
    assert_eq!((read.role, read.disabled), (k4, true));
}

/// A custom key that names no role of its kind is refused, and nothing is
/// written. A new role's key is a UUID.
pub async fn a_custom_key_that_names_no_role_is_refused<S: Store>(store: &S) {
    use crate::conformance::{space, user};
    use crate::model::{AccessRule, Principal, ServerRole, SpaceRole};
    let (k4, k2) = (
        ServerRole::parse(K4).unwrap(),
        SpaceRole::parse(K2).unwrap(),
    );
    let mgr = user("mgr");
    store.insert_user(&mgr).await.unwrap();
    let mut changed = mgr.clone();
    changed.role = k4;
    assert_eq!(store.update_user(&changed).await, Err(StoreError::NotFound));
    assert_eq!(store.user(mgr.id).await.unwrap().unwrap(), mgr);
    let mut made = user("made");
    made.role = k4;
    assert_eq!(store.insert_user(&made).await, Err(StoreError::NotFound));
    assert_eq!(store.user(made.id).await.unwrap(), None);
    let sales = space("sales", &mgr);
    store.insert_space(&sales).await.unwrap();
    let rule = |role| AccessRule {
        created_at: T0,
        space_id: sales.id,
        principal: Principal::User(mgr.id),
        role,
        galaxy_bound: false,
    };
    assert_eq!(
        store.put_access_rule(&rule(k2)).await,
        Err(StoreError::NotFound)
    );
    store
        .put_access_rule(&rule(SpaceRole::Viewer))
        .await
        .unwrap();
    assert_eq!(
        store.replace_access_rules(sales.id, &[rule(k2)]).await,
        Err(StoreError::NotFound)
    );
    assert_eq!(
        store.list_access_rules(sales.id).await.unwrap(),
        [rule(SpaceRole::Viewer)]
    );
    // A key of the other kind is no role of this one.
    store
        .insert_role(&custom(RoleKind::Space, K4, "log-reader", &[]))
        .await
        .unwrap();
    assert_eq!(store.update_user(&changed).await, Err(StoreError::NotFound));
    // A new role's key is a UUID.
    let word = custom(RoleKind::Space, "not-a-uuid", "other", &[]);
    assert!(matches!(
        store.insert_role(&word).await,
        Err(StoreError::Invalid(_))
    ));
}

/// A space's row, its rules and the end of its content sessions are one
/// write: a refusal of any part changes nothing.
pub async fn a_space_s_access_is_written_together<S: Store>(store: &S) {
    let owner = super::user("pub-owner");
    store.insert_user(&owner).await.unwrap();
    let sales = super::space("sales", &owner);
    store.insert_space(&sales).await.unwrap();
    let sales = store.space(sales.id).await.unwrap().unwrap();
    let signed_in = super::session(&owner, "s-owner");
    store.insert_session(&signed_in).await.unwrap();
    let content = super::content_session(store, &signed_in, &sales, "c-owner").await;
    store.insert_content_session(&content).await.unwrap();
    let rule = |role| AccessRule {
        created_at: T0,
        space_id: sales.id,
        principal: Principal::User(owner.id),
        role,
        galaxy_bound: false,
    };
    store
        .put_access_rule(&rule(SpaceRole::Viewer))
        .await
        .unwrap();

    let mut open = sales.clone();
    open.visibility = Visibility::AllUsers;
    let mut stale = open.clone();
    stale.revision += 1;
    let gone = rule(SpaceRole::parse(K_GONE).unwrap());
    for (space, rules, refused) in [
        (&stale, rule(SpaceRole::Owner), StoreError::Conflict),
        (&open, gone, StoreError::NotFound),
    ] {
        assert_eq!(
            store.write_access(space, &[rules]).await,
            Err(refused.clone()),
            "{refused:?}"
        );
        assert_eq!(store.space(sales.id).await.unwrap(), Some(sales.clone()));
        assert_eq!(
            store.list_access_rules(sales.id).await.unwrap(),
            [rule(SpaceRole::Viewer)]
        );
        assert!(
            store
                .content_session_by_hash("c-owner")
                .await
                .unwrap()
                .is_some()
        );
    }
    // A rule of another space.
    let mut other = rule(SpaceRole::Owner);
    other.space_id = openseat_types::id::SpaceId::new();
    assert_eq!(
        store.write_access(&open, &[other]).await,
        Err(StoreError::Conflict)
    );

    let stored = store
        .write_access(&open, &[rule(SpaceRole::Owner)])
        .await
        .unwrap();
    assert_eq!(
        (stored.visibility, stored.revision),
        (Visibility::AllUsers, sales.revision + 1)
    );
    assert_eq!(store.space(sales.id).await.unwrap(), Some(stored));
    assert_eq!(
        store.list_access_rules(sales.id).await.unwrap(),
        [rule(SpaceRole::Owner)]
    );
    assert_eq!(
        store.content_session_by_hash("c-owner").await.unwrap(),
        None
    );
}

/// A custom space role that is not [`K2`].
const K3: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a63";
/// A key no role has.
const K_GONE: &str = "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a6f";

/// A token of `owner` with these entries, stored. `live` says whether it
/// has not expired at [`T0`].
async fn scoped<S: Store>(store: &S, owner: &User, scopes: &[&str], live: bool) -> Token {
    let mut made = token(
        owner,
        &format!("hash-{}", openseat_types::id::TokenId::new()),
    );
    made.scopes = scopes.iter().map(|s| (*s).to_owned()).collect();
    made.expires_at = if live { T0 + 1000 } else { T0 };
    store.insert_token(&made).await.unwrap();
    made
}

/// Two custom space roles and a custom server role that has the name of
/// the first, and an account.
async fn roles_for_tokens<S: Store>(store: &S) -> User {
    let owner = super::user("pub-owner");
    store.insert_user(&owner).await.unwrap();
    for role in [
        custom(RoleKind::Space, K2, "log-reader", &[Perm::SpaceOpen]),
        custom(RoleKind::Space, K3, "other-reader", &[Perm::SpaceOpen]),
        custom(RoleKind::Server, K4, "log-reader", &[]),
    ] {
        store.insert_role(&role).await.unwrap();
    }
    owner
}

async fn revision_of<S: Store>(store: &S, kind: RoleKind, key: &str) -> i64 {
    store.role(kind, key).await.unwrap().unwrap().revision
}

async fn is_there<S: Store>(store: &S, token: &Token) -> bool {
    store.token(token.id).await.unwrap().is_some()
}

/// Deleting a role removes the tokens that name it, and says which of them
/// had not expired. No other token is touched.
pub async fn deleting_a_role_revokes_the_tokens_that_name_it<S: Store>(store: &S) {
    let owner = roles_for_tokens(store).await;
    let k2 = format!("space-role:{K2}");
    let mut named = [
        scoped(store, &owner, &[&k2], true).await,
        scoped(store, &owner, &["read", &format!("{k2}:sales")], true).await,
    ];
    named.sort_by_key(|t| t.id);
    let expired = scoped(store, &owner, &[&k2], false).await;
    let left = [
        scoped(store, &owner, &[&format!("space-role:{K3}")], true).await,
        scoped(store, &owner, &["read"], true).await,
        scoped(store, &owner, &[&format!("server-role:{K4}")], true).await,
    ];
    let mut labelled = token(&owner, "hash-labelled");
    labelled.label = format!("\"{k2}\" \"{k2}:");
    store.insert_token(&labelled).await.unwrap();

    let revision = revision_of(store, RoleKind::Space, K2).await;
    let deleted = store
        .delete_role(RoleKind::Space, K2, revision, None, T0)
        .await
        .unwrap();
    assert_eq!(deleted.revoked, named);
    assert_eq!(
        deleted.access_revision,
        store.access_revision().await.unwrap()
    );
    for gone in named.iter().chain([&expired]) {
        assert!(!is_there(store, gone).await, "{:?}", gone.scopes);
    }
    for stays in left.iter().chain([&labelled]) {
        assert!(is_there(store, stays).await, "{:?}", stays.scopes);
    }
    // Already gone: nothing moves and nothing is revoked.
    let again = store
        .delete_role(RoleKind::Space, K2, revision, None, T0)
        .await
        .unwrap();
    assert_eq!(again.revoked, []);
    assert_eq!(again.access_revision, deleted.access_revision);
    // The server role of the same name has its own tokens.
    let revision = revision_of(store, RoleKind::Server, K4).await;
    let deleted = store
        .delete_role(RoleKind::Server, K4, revision, None, T0)
        .await
        .unwrap();
    assert_eq!(deleted.revoked, [left[2].clone()]);
    assert!(is_there(store, &left[0]).await);
}

/// A delete that is refused removes no token.
pub async fn a_refused_delete_revokes_nothing<S: Store>(store: &S) {
    let owner = roles_for_tokens(store).await;
    let live = scoped(store, &owner, &[&format!("space-role:{K2}")], true).await;
    let expired = scoped(store, &owner, &[&format!("space-role:{K2}")], false).await;
    let sales = super::space("sales", &owner);
    store.insert_space(&sales).await.unwrap();
    store
        .put_access_rule(&AccessRule {
            created_at: T0,
            space_id: sales.id,
            principal: Principal::User(owner.id),
            role: SpaceRole::parse(K2).unwrap(),
            galaxy_bound: false,
        })
        .await
        .unwrap();
    let revision = revision_of(store, RoleKind::Space, K2).await;
    assert!(matches!(
        store
            .delete_role(RoleKind::Space, K2, revision, None, T0)
            .await,
        Err(StoreError::InUse)
    ));
    assert!(matches!(
        store
            .delete_role(RoleKind::Space, K2, revision + 1, Some("viewer"), T0)
            .await,
        Err(StoreError::Conflict)
    ));
    assert!(is_there(store, &live).await && is_there(store, &expired).await);
}

/// The holders move to the replacement; the tokens do not follow it.
pub async fn a_delete_with_a_replacement_revokes_too<S: Store>(store: &S) {
    let owner = roles_for_tokens(store).await;
    let live = scoped(store, &owner, &[&format!("space-role:{K2}:sales")], true).await;
    let sales = super::space("sales", &owner);
    store.insert_space(&sales).await.unwrap();
    store
        .put_access_rule(&AccessRule {
            created_at: T0,
            space_id: sales.id,
            principal: Principal::User(owner.id),
            role: SpaceRole::parse(K2).unwrap(),
            galaxy_bound: false,
        })
        .await
        .unwrap();
    let revision = revision_of(store, RoleKind::Space, K2).await;
    let deleted = store
        .delete_role(RoleKind::Space, K2, revision, Some("viewer"), T0)
        .await
        .unwrap();
    assert_eq!(deleted.revoked, std::slice::from_ref(&live));
    assert!(!is_there(store, &live).await);
    assert_eq!(
        store
            .role_use(RoleKind::Space, "viewer")
            .await
            .unwrap()
            .rules,
        1
    );
}

/// The tokens of a role that have not expired: by id, to a limit, with the
/// count of all of them.
pub async fn the_tokens_of_a_role_are_counted_and_listed_to_a_limit<S: Store>(store: &S) {
    let owner = roles_for_tokens(store).await;
    let k2 = format!("space-role:{K2}");
    let mut named = [
        scoped(store, &owner, &[&k2], true).await,
        scoped(store, &owner, &[&format!("{k2}:sales")], true).await,
        scoped(store, &owner, &["read", &k2], true).await,
    ];
    named.sort_by_key(|t| t.id);
    scoped(store, &owner, &[&k2], false).await;
    scoped(store, &owner, &[&format!("space-role:{K3}")], true).await;
    let (listed, count) = store
        .tokens_of_role(RoleKind::Space, K2, T0, 2)
        .await
        .unwrap();
    assert_eq!((listed.as_slice(), count), (&named[..2], 3));
    assert_eq!(
        store
            .tokens_of_role(RoleKind::Server, K2, T0, 2)
            .await
            .unwrap(),
        (vec![], 0)
    );
}

/// A token is written only when every role it names is there.
pub async fn a_token_naming_a_missing_role_is_not_written<S: Store>(store: &S) {
    let owner = roles_for_tokens(store).await;
    for scopes in [
        vec![format!("space-role:{K_GONE}")],
        vec!["read".to_owned(), format!("server-role:{K_GONE}")],
        // A server role's key is no space role.
        vec![format!("space-role:{K4}:sales")],
        vec![format!("space-role:{K2}"), format!("space-role:{K_GONE}")],
    ] {
        let mut made = token(&owner, "hash-missing");
        made.scopes = scopes;
        assert!(
            matches!(store.insert_token(&made).await, Err(StoreError::NotFound)),
            "{:?}",
            made.scopes
        );
        assert!(!is_there(store, &made).await, "{:?}", made.scopes);
    }
    let seeded = scoped(
        store,
        &owner,
        &["space-role:viewer", "server-role:admin"],
        true,
    )
    .await;
    assert!(is_there(store, &seeded).await);
}

#[cfg(feature = "testing")]
pub use with_raw_writes::*;

#[cfg(feature = "testing")]
mod with_raw_writes {
    use super::*;
    use crate::HubStore;
    use crate::conformance::{T0, group, space, user};
    use crate::model::{
        AccessRule, Principal, SpaceRole, note_unknown_permission, note_unknown_role_kind,
    };
    use crate::repo::{AccessRepo, SpaceRepo, UserRepo};
    use crate::testing_roles::{self, KeyAt};
    use openseat_types::permissions::{Perm, PermSet};

    /// A role in use is moved to its replacement in one step.
    pub async fn a_role_in_use_is_moved_to_its_replacement_in_one_step(store: &HubStore) {
        let carol = user("carol");
        let dave = user("dave");
        store.insert_user(&carol).await.unwrap();
        store.insert_user(&dave).await.unwrap();
        let sales = space("sales", &carol);
        store.insert_space(&sales).await.unwrap();
        store
            .insert_role(&custom(
                RoleKind::Space,
                K2,
                "log-reader",
                &[Perm::SpaceOpen],
            ))
            .await
            .unwrap();
        let rules: Vec<_> = [carol.id, dave.id]
            .into_iter()
            .map(|u| AccessRule {
                created_at: T0,
                space_id: sales.id,
                principal: Principal::User(u),
                role: SpaceRole::Viewer,
                galaxy_bound: false,
            })
            .collect();
        for rule in &rules {
            store.put_access_rule(rule).await.unwrap();
            testing_roles::write_key(
                store,
                KeyAt::Rule {
                    space: sales.id,
                    principal: rule.principal,
                },
                K2,
            )
            .await
            .unwrap();
        }
        let rev = store
            .role(RoleKind::Space, K2)
            .await
            .unwrap()
            .unwrap()
            .revision;
        assert_eq!(
            store.delete_role(RoleKind::Space, K2, rev, None, T0).await,
            Err(StoreError::InUse)
        );
        for rule in &rules {
            let at = KeyAt::Rule {
                space: sales.id,
                principal: rule.principal,
            };
            assert_eq!(
                testing_roles::stored_key(store, at)
                    .await
                    .unwrap()
                    .as_deref(),
                Some(K2)
            );
        }
        store
            .insert_role(&custom(RoleKind::Server, K4, "reviewer", &[]))
            .await
            .unwrap();
        // The replacement must be a role of the same kind, and another one.
        for bad in [K4, K2] {
            assert_eq!(
                store
                    .delete_role(RoleKind::Space, K2, rev, Some(bad), T0)
                    .await,
                Err(StoreError::NotFound),
                "{bad}"
            );
        }
        let before = store.access_revision().await.unwrap();
        let after = store
            .delete_role(RoleKind::Space, K2, rev, Some("viewer"), T0)
            .await
            .unwrap();
        assert_eq!(after.access_revision, before + 1);
        assert_eq!(store.role(RoleKind::Space, K2).await.unwrap(), None);
        for rule in &rules {
            let at = KeyAt::Rule {
                space: sales.id,
                principal: rule.principal,
            };
            assert_eq!(
                testing_roles::stored_key(store, at)
                    .await
                    .unwrap()
                    .as_deref(),
                Some("viewer")
            );
        }

        // A server role held by an account and by a group.
        let support = group("support");
        store.insert_group(&support).await.unwrap();
        let reviewer = store.role(RoleKind::Server, K4).await.unwrap().unwrap();
        store
            .set_group_server_role(
                support.id,
                support.revision,
                Some((K4, reviewer.revision)),
                T0,
            )
            .await
            .unwrap();
        testing_roles::write_key(store, KeyAt::User(carol.id), K4)
            .await
            .unwrap();
        assert_eq!(
            store.role_use(RoleKind::Server, K4).await.unwrap(),
            RoleUse {
                users: 1,
                groups: 1,
                ..RoleUse::default()
            }
        );
        assert_eq!(
            store
                .delete_role(RoleKind::Server, K4, reviewer.revision, None, T0)
                .await,
            Err(StoreError::InUse)
        );
        let carol_before = store.user(carol.id).await.unwrap().unwrap().revision;
        let group_before = store.group(support.id).await.unwrap().unwrap().revision;
        store
            .delete_role(
                RoleKind::Server,
                K4,
                reviewer.revision,
                Some("publisher"),
                T0 + 5,
            )
            .await
            .unwrap();
        // What was moved is changed: its revision moves, as its own updates do.
        let carol_after = store.user(carol.id).await.unwrap().unwrap();
        assert_eq!(carol_after.revision, carol_before + 1);
        assert_eq!(carol_after.updated_at, T0 + 5);
        let group_after = store.group(support.id).await.unwrap().unwrap();
        assert_eq!(group_after.revision, group_before + 1);
        assert_eq!(group_after.updated_at, T0 + 5);
        assert_eq!(
            testing_roles::stored_key(store, KeyAt::User(carol.id))
                .await
                .unwrap()
                .as_deref(),
            Some("publisher")
        );
        assert_eq!(
            store.group_server_roles().await.unwrap(),
            [(support.id, "publisher".to_owned())]
        );
    }

    /// An update keeps the permission names this release does not know: a
    /// newer release wrote them.
    pub async fn an_update_keeps_the_permissions_this_release_does_not_know(store: &HubStore) {
        testing_roles::insert_raw_role(
            store,
            "space",
            K2,
            "log-reader",
            "space.logs.read space.nope space.open",
        )
        .await
        .unwrap();
        let mut row = store.role(RoleKind::Space, K2).await.unwrap().unwrap();
        row.permissions = RolePerms::Set(PermSet::of(&[Perm::SpaceOpen, Perm::SpaceRunsRead]));
        store.update_role(&row).await.unwrap();
        assert_eq!(
            testing_roles::raw_permissions(store, "space", K2)
                .await
                .unwrap(),
            "space.nope space.open space.runs.read"
        );
    }

    /// A role this release can only partly read keeps what it knows: a
    /// permission it does not know, one of the other kind, and a role of a
    /// kind it does not know are left out and noted.
    pub async fn a_role_this_release_cannot_fully_read_keeps_what_it_knows(store: &HubStore) {
        testing_roles::insert_raw_role(
            store,
            "space",
            K2,
            "log-reader",
            "server.users.read space.logs.read space.nope space.open",
        )
        .await
        .unwrap();
        let row = store.role(RoleKind::Space, K2).await.unwrap().unwrap();
        assert_eq!(
            row.permissions,
            RolePerms::Set(PermSet::of(&[Perm::SpaceLogsRead, Perm::SpaceOpen]))
        );
        // Noted by the read: the second note says it was seen already.
        assert!(!note_unknown_permission("space.nope"));
        assert!(!note_unknown_permission("server.users.read"));
        testing_roles::insert_raw_role(
            store,
            "planet",
            "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a64",
            "gx",
            "space.open",
        )
        .await
        .unwrap();
        assert_eq!(store.list_roles().await.unwrap().len(), 11);
        assert!(!note_unknown_role_kind("planet"));
        assert_eq!(
            store
                .role(RoleKind::Space, "0193e9a2-7c41-7d3e-9b8a-4f2c1d0e5a64")
                .await
                .unwrap(),
            None
        );
    }

    /// The groups that hold a server role are listed, and a role's use
    /// counts its holders.
    pub async fn the_groups_that_hold_a_server_role_are_listed(store: &HubStore) {
        let carol = user("carol");
        store.insert_user(&carol).await.unwrap();
        let (a, b, c) = (group("a"), group("b"), group("c"));
        for g in [&a, &b, &c] {
            store.insert_group(g).await.unwrap();
        }
        assert_eq!(store.group_server_roles().await.unwrap(), []);
        testing_roles::write_key(store, KeyAt::GroupRole(b.id), "publisher")
            .await
            .unwrap();
        assert_eq!(
            store.group_server_roles().await.unwrap(),
            [(b.id, "publisher".to_owned())]
        );
        // `carol` is a publisher, and group `b` holds the role too.
        assert_eq!(
            store.role_use(RoleKind::Server, "publisher").await.unwrap(),
            RoleUse {
                users: 1,
                groups: 1,
                ..RoleUse::default()
            }
        );
        // A rule `viewer` in two spaces.
        for name in ["sales", "stock"] {
            let s = space(name, &carol);
            store.insert_space(&s).await.unwrap();
            store
                .put_access_rule(&AccessRule {
                    created_at: T0,
                    space_id: s.id,
                    principal: Principal::User(carol.id),
                    role: SpaceRole::Viewer,
                    galaxy_bound: false,
                })
                .await
                .unwrap();
        }
        let used = store.role_use(RoleKind::Space, "viewer").await.unwrap();
        assert_eq!((used.rules, used.spaces), (2, 2));
        assert_eq!((used.users, used.groups), (0, 0));
    }
    /// Other text than a word or a canonical UUID still reads as `Unknown`,
    /// and an update that cannot write it keeps it.
    pub async fn other_text_still_reads_as_unknown_and_is_kept(store: &HubStore) {
        use crate::model::ServerRole;
        let carol = user("carol");
        store.insert_user(&carol).await.unwrap();
        testing_roles::write_key(store, KeyAt::User(carol.id), "galaxy-role")
            .await
            .unwrap();
        let read = store.user(carol.id).await.unwrap().unwrap();
        assert_eq!(read.role, ServerRole::Unknown);
        let mut disabled = read.clone();
        disabled.disabled = true;
        store.update_user(&disabled).await.unwrap();
        // Still the same text in the column.
        assert_eq!(
            store
                .role_use(RoleKind::Server, "galaxy-role")
                .await
                .unwrap()
                .users,
            1
        );
    }
}
