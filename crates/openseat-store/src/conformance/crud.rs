//! Reading and writing each kind of row.

use super::{
    T0, alias, auth_code, bundle, change, content_session, deployment, device_code, domain,
    environment, generated_address, group, session, space, token, user, version,
};
use crate::model::{
    AccessRule, AddressAdded, AttemptPolicy, ChangeKind, ChangeState, DeploymentState, DeviceCode,
    DeviceCodeState, DevicePoll, DeviceStart, DeviceStartLimit, EnvironmentKind, EnvironmentState,
    Group, Identity, IdentityId, LOCAL_SOURCE, LoginAttempt, LoginReservation, Owner, Principal,
    SecretChange, ServerRole, SpaceRole, User,
};
use crate::repo::{EventRepo, Store, StoreError};
use openseat_types::event::Event;
use openseat_types::id::{
    BundleId, ChangeId, DeploymentId, EnvironmentId, GalaxyId, GroupId, SessionId, SpaceId,
    TokenId, UserId, VersionId,
};
use openseat_types::plan::VersionPlan;
use openseat_types::project::Visibility;
use openseat_types::units::Duration;
use openseat_types::{ErrorCode, Fault};
use std::net::IpAddr;

pub async fn users<S: Store>(store: &S) {
    let mut ada = user("ada");
    ada.email = Some("ada@example.org".to_owned());
    ada.role = ServerRole::Admin;
    ada.must_change_password = true;
    ada.otp_expires_at = Some(T0 + 1000);
    let bob = user("bob");

    store.insert_user(&ada).await.unwrap();
    store.insert_user(&bob).await.unwrap();
    assert_eq!(store.user(ada.id).await.unwrap(), Some(ada.clone()));
    assert_eq!(store.user_by_name("bob").await.unwrap(), Some(bob.clone()));
    assert_eq!(store.user(UserId::new()).await.unwrap(), None);
    assert_eq!(store.user_by_name("nobody").await.unwrap(), None);
    assert_eq!(
        store.list_users().await.unwrap(),
        [ada.clone(), bob.clone()]
    );

    // A name is unique, and names differ by case.
    assert_eq!(
        store.insert_user(&user("ada")).await,
        Err(StoreError::NameTaken)
    );
    store.insert_user(&user("Ada")).await.unwrap();

    let mut changed = ada.clone();
    changed.disabled = true;
    changed.email = None;
    changed.updated_at = T0 + 5;
    let stored = store.update_user(&changed).await.unwrap();
    assert_eq!(stored.revision, 2);
    assert!(stored.disabled);
    assert_eq!(store.user(ada.id).await.unwrap(), Some(stored));

    let mut renamed = bob.clone();
    renamed.name = "ada".to_owned();
    assert_eq!(
        store.update_user(&renamed).await,
        Err(StoreError::NameTaken)
    );
    assert_eq!(
        store.update_user(&user("ghost")).await,
        Err(StoreError::NotFound)
    );
}

pub async fn spaces<S: Store>(store: &S) {
    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();

    let mut sales = space("sales", &owner);
    sales.title = Some("Sales — żółć".to_owned());
    sales.visibility = Visibility::AllUsers;
    sales.settings.capacity.max_instances = Some(5);
    sales.settings.capacity.idle_timeout = Some(Duration::from_mins(10));
    sales
        .settings
        .launch
        .env
        .insert("LEVEL".to_owned(), "'); DROP TABLE spaces; --".to_owned());
    let api = space("api-1", &owner);

    store.insert_space(&sales).await.unwrap();
    store.insert_space(&api).await.unwrap();
    assert_eq!(store.space(sales.id).await.unwrap(), Some(sales.clone()));
    assert_eq!(
        store.space_by_name("api-1").await.unwrap(),
        Some(api.clone())
    );
    assert_eq!(store.space(SpaceId::new()).await.unwrap(), None);
    assert_eq!(
        store.list_spaces().await.unwrap(),
        [api.clone(), sales.clone()]
    );
    assert_eq!(
        store.insert_space(&space("sales", &owner)).await,
        Err(StoreError::NameTaken)
    );

    // A space must have an owner that exists.
    let stranger = user("stranger");
    assert_eq!(
        store.insert_space(&space("orphan", &stranger)).await,
        Err(StoreError::InUse)
    );

    let mut changed = sales.clone();
    changed.active_version_id = Some(VersionId::new());
    changed.secrets_revision = 3;
    changed.visibility = Visibility::Public;
    changed.updated_at = T0 + 9;
    // The active version must be a stored version of the space.
    assert_eq!(
        store.update_space(&changed).await,
        Err(StoreError::NotFound)
    );
    changed.active_version_id = None;
    let stored = store.update_space(&changed).await.unwrap();
    assert_eq!(stored.revision, 2);
    assert_eq!(store.space(sales.id).await.unwrap(), Some(stored.clone()));

    // Deleting needs the current revision, and is safe to repeat.
    assert_eq!(
        store.delete_space(sales.id, 1).await,
        Err(StoreError::Conflict)
    );
    store.delete_space(sales.id, stored.revision).await.unwrap();
    store.delete_space(sales.id, stored.revision).await.unwrap();
    assert_eq!(store.space(sales.id).await.unwrap(), None);
    // The name is free again.
    store.insert_space(&space("sales", &owner)).await.unwrap();
}

/// A write of a space's own row does not give the space to a galaxy, or to an
/// owner this release does not know: only a move does the first. It is
/// refused, and the row stays as it was.
pub async fn a_write_of_a_space_gives_it_to_no_galaxy<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();

    for owner in [Owner::Galaxy(GalaxyId::new()), Owner::Unknown] {
        let mut ingest = space("ingest", &ada);
        ingest.owner = owner;
        assert!(
            matches!(
                store.insert_space(&ingest).await,
                Err(StoreError::Invalid(_))
            ),
            "{owner:?}"
        );
        assert_eq!(store.space(ingest.id).await.unwrap(), None);

        let mut given = sales.clone();
        given.owner = owner;
        given.title = Some("Given away".to_owned());
        assert!(
            matches!(
                store.update_space(&given).await,
                Err(StoreError::Invalid(_))
            ),
            "{owner:?}"
        );
        assert!(
            matches!(
                store.write_access(&given, &[], &[]).await,
                Err(StoreError::Invalid(_))
            ),
            "{owner:?}"
        );
        let activated = store.activate_job_version(&given, None).await;
        assert!(
            matches!(activated, Err(StoreError::Invalid(_))),
            "{owner:?}: {activated:?}"
        );
        // The row and its revision are as they were.
        assert_eq!(store.space(sales.id).await.unwrap(), Some(sales.clone()));
    }
}

pub async fn leases<S: Store>(store: &S) {
    let first = store
        .acquire_lease("scheduler", "a", 1000, T0)
        .await
        .unwrap()
        .expect("a free lease is granted");
    assert_eq!((first.fencing, first.expires_at), (1, T0 + 1000));
    assert_eq!(first.holder, "a");

    // Another holder is refused while the lease is valid.
    assert_eq!(
        store
            .acquire_lease("scheduler", "b", 1000, T0 + 999)
            .await
            .unwrap(),
        None
    );

    // The holder renews, and keeps its fencing number.
    let renewed = store
        .acquire_lease("scheduler", "a", 1000, T0 + 500)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((renewed.fencing, renewed.expires_at), (1, T0 + 1500));

    // At the moment of expiry the lease is free, and the number rises.
    let taken = store
        .acquire_lease("scheduler", "b", 1000, T0 + 1500)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((taken.holder.as_str(), taken.fencing), ("b", 2));
    assert_eq!(
        store
            .acquire_lease("scheduler", "a", 1000, T0 + 1600)
            .await
            .unwrap(),
        None
    );

    // A release by someone who does not hold the lease changes nothing.
    store
        .release_lease("scheduler", "a", T0 + 1700)
        .await
        .unwrap();
    assert_eq!(
        store
            .acquire_lease("scheduler", "a", 1000, T0 + 1700)
            .await
            .unwrap(),
        None
    );

    // A release by the holder frees it at once.
    store
        .release_lease("scheduler", "b", T0 + 1800)
        .await
        .unwrap();
    let again = store
        .acquire_lease("scheduler", "a", 1000, T0 + 1800)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again.fencing, 3);

    // A holder that renews after its lease expired gets a new number: it
    // cannot know that nobody held the lease in between.
    let late = store
        .acquire_lease("scheduler", "a", 1000, T0 + 5000)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(late.fencing, 4);

    // Leases with different names are independent.
    let other = store
        .acquire_lease("retention", "b", 1000, T0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(other.fencing, 1);
}

pub async fn events<S: Store>(store: &S) {
    let space_a = SpaceId::new();
    let space_b = SpaceId::new();
    let actor = UserId::new();
    let mut all = Vec::new();
    for n in 0..5_i64 {
        let space = if n % 2 == 0 { space_a } else { space_b };
        // Ids made in the same millisecond have no order among themselves.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        all.push(
            Event::new("instance.crashed", T0 + n)
                .space(space)
                .actor(actor, Some("2001:db8::1".parse().unwrap()))
                .reason(ErrorCode::InstanceOomKilled)
                .detail(serde_json::json!({"n": n, "text": "żółć '\" \\"})),
        );
    }
    all.push(Event::new("hub.started", T0 + 5));

    store.insert_events(&all).await.unwrap();
    store.insert_events(&all[..2]).await.unwrap();
    store.insert_events(&[]).await.unwrap();

    let newest_first: Vec<_> = all.iter().rev().cloned().collect();
    assert_eq!(
        store.list_events(None, None, 100).await.unwrap(),
        newest_first
    );
    assert_eq!(
        store.list_events(None, None, 2).await.unwrap(),
        newest_first[..2]
    );

    let of_a = store.list_events(Some(space_a), None, 100).await.unwrap();
    assert_eq!(of_a, [all[4].clone(), all[2].clone(), all[0].clone()]);

    let page = store.list_events(None, Some(all[3].id), 2).await.unwrap();
    assert_eq!(page, [all[2].clone(), all[1].clone()]);

    assert_eq!(store.delete_events_before(T0 + 3).await.unwrap(), 3);
    assert_eq!(store.list_events(None, None, 100).await.unwrap().len(), 3);
    assert_eq!(store.delete_events_before(T0 + 3).await.unwrap(), 0);
}

/// The whole log read forward: from an id, from a time, from both.
pub async fn all_events_forward(store: &crate::HubStore) {
    let space = SpaceId::new();
    let mut all = Vec::new();
    for n in 0..6_i64 {
        // Ids made in the same millisecond have no order among themselves.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        // The times do not follow the ids: the third event says it is older.
        let at = if n == 2 { T0 } else { T0 + n };
        let event = Event::new("instance.crashed", at).detail(serde_json::json!({ "n": n }));
        all.push(if n % 2 == 0 {
            event.space(space)
        } else {
            event
        });
    }
    store.insert_events(&all).await.unwrap();
    for after in [None, Some(0), Some(2), Some(5)] {
        for since in [None, Some(T0), Some(T0 + 1), Some(T0 + 4), Some(T0 + 9)] {
            for limit in [1, 2, 10] {
                let want: Vec<Event> = all
                    .iter()
                    .skip(after.map_or(0, |at: usize| at + 1))
                    .filter(|event| since.is_none_or(|since| event.created_at >= since))
                    .take(limit)
                    .cloned()
                    .collect();
                let id = after.map(|at| all[at].id);
                let read = store
                    .list_all_events_after(id, since, u32::try_from(limit).unwrap())
                    .await
                    .unwrap();
                assert_eq!(read, want, "{after:?} {since:?} {limit}");
            }
        }
    }
}

pub async fn groups_and_identities<S: Store>(store: &S) {
    let ada = user("ada");
    let bob = user("bob");
    store.insert_user(&ada).await.unwrap();
    store.insert_user(&bob).await.unwrap();

    let staff = group("staff");
    let analysts = group("analysts");
    store.insert_group(&staff).await.unwrap();
    store.insert_group(&staff).await.unwrap();
    store.insert_group(&analysts).await.unwrap();
    assert_eq!(store.group(staff.id).await.unwrap(), Some(staff.clone()));
    assert_eq!(
        store.group_by_name("analysts").await.unwrap(),
        Some(analysts.clone())
    );
    assert_eq!(store.group(GroupId::new()).await.unwrap(), None);
    assert_eq!(store.group_by_name("nobody").await.unwrap(), None);
    assert_eq!(
        store.list_groups().await.unwrap(),
        [analysts.clone(), staff.clone()]
    );
    assert_eq!(
        store.insert_group(&group("staff")).await,
        Err(StoreError::NameTaken)
    );

    let mut renamed = staff.clone();
    renamed.name = "everyone".to_owned();
    renamed.updated_at = T0 + 1;
    let staff = store.update_group(&renamed).await.unwrap();
    assert_eq!(staff.revision, 2);
    assert_eq!(store.group(staff.id).await.unwrap(), Some(staff.clone()));
    assert_eq!(
        store.update_group(&renamed).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store.update_group(&group("ghost")).await,
        Err(StoreError::NotFound)
    );
    let mut clash = analysts.clone();
    clash.name = "everyone".to_owned();
    assert_eq!(store.update_group(&clash).await, Err(StoreError::NameTaken));

    // Membership: adding twice is one membership.
    store.add_group_member(staff.id, bob.id, T0).await.unwrap();
    store.add_group_member(staff.id, ada.id, T0).await.unwrap();
    store
        .add_group_member(staff.id, ada.id, T0 + 5)
        .await
        .unwrap();
    store
        .add_group_member(analysts.id, ada.id, T0)
        .await
        .unwrap();
    assert_eq!(
        store.list_group_members(staff.id).await.unwrap(),
        [ada.clone(), bob.clone()]
    );
    assert_eq!(
        store.list_groups_of_user(ada.id).await.unwrap(),
        [analysts.clone(), staff.clone()]
    );
    assert_eq!(
        store.list_groups_of_user(bob.id).await.unwrap(),
        vec![staff.clone()]
    );
    // A member must be an account, and a group must exist.
    assert_eq!(
        store.add_group_member(staff.id, UserId::new(), T0).await,
        Err(StoreError::InUse)
    );
    assert_eq!(
        store.add_group_member(GroupId::new(), ada.id, T0).await,
        Err(StoreError::InUse)
    );

    store.remove_group_member(staff.id, ada.id).await.unwrap();
    store.remove_group_member(staff.id, ada.id).await.unwrap();
    assert_eq!(
        store.list_group_members(staff.id).await.unwrap(),
        vec![bob.clone()]
    );

    // Setting the members replaces them, and changes nothing if one of
    // them is not an account.
    store
        .set_group_members(analysts.id, &[bob.id], T0)
        .await
        .unwrap();
    assert_eq!(
        store.list_group_members(analysts.id).await.unwrap(),
        vec![bob.clone()]
    );
    assert_eq!(
        store
            .set_group_members(analysts.id, &[ada.id, UserId::new()], T0)
            .await,
        Err(StoreError::InUse)
    );
    assert_eq!(
        store.list_group_members(analysts.id).await.unwrap(),
        vec![bob.clone()]
    );
    store
        .set_group_members(analysts.id, &[ada.id, bob.id], T0)
        .await
        .unwrap();
    assert_eq!(
        store.list_group_members(analysts.id).await.unwrap(),
        [ada.clone(), bob.clone()]
    );
    store.set_group_members(analysts.id, &[], T0).await.unwrap();
    assert_eq!(store.list_group_members(analysts.id).await.unwrap(), []);

    // Deleting a group needs the current revision, removes its memberships
    // and the rules that name it, and is safe to repeat.
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    store
        .put_access_rule(&AccessRule {
            created_at: T0,
            space_id: sales.id,
            principal: Principal::Group(staff.id),
            role: SpaceRole::Viewer,
            galaxy_bound: false,
        })
        .await
        .unwrap();
    assert_eq!(
        store.delete_group(staff.id, 1).await,
        Err(StoreError::Conflict)
    );
    store.delete_group(staff.id, staff.revision).await.unwrap();
    store.delete_group(staff.id, staff.revision).await.unwrap();
    assert_eq!(store.group(staff.id).await.unwrap(), None);
    assert_eq!(store.list_groups_of_user(bob.id).await.unwrap(), []);
    assert_eq!(store.list_access_rules(sales.id).await.unwrap(), []);

    // Identities.
    let first = Identity {
        id: IdentityId::new(),
        created_at: T0,
        user_id: ada.id,
        provider: "oidc".to_owned(),
        subject: "subject-1".to_owned(),
    };
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let second = Identity {
        id: IdentityId::new(),
        subject: "subject-2".to_owned(),
        ..first.clone()
    };
    store.insert_identity(&first).await.unwrap();
    store.insert_identity(&first).await.unwrap();
    store.insert_identity(&second).await.unwrap();
    assert_eq!(
        store
            .identity_by_subject("oidc", "subject-1")
            .await
            .unwrap(),
        Some(first.clone())
    );
    assert_eq!(
        store
            .identity_by_subject("saml", "subject-1")
            .await
            .unwrap(),
        None
    );
    // One external identity belongs to one account.
    let stolen = Identity {
        id: IdentityId::new(),
        user_id: bob.id,
        ..first.clone()
    };
    assert_eq!(
        store.insert_identity(&stolen).await,
        Err(StoreError::NameTaken)
    );
    assert_eq!(
        store.list_identities(ada.id).await.unwrap(),
        [first.clone(), second.clone()]
    );
    store.delete_identity(first.id).await.unwrap();
    store.delete_identity(first.id).await.unwrap();
    assert_eq!(store.list_identities(ada.id).await.unwrap(), [second]);
}

fn identity(owner: &User, provider: &str, subject: &str) -> Identity {
    Identity {
        id: IdentityId::new(),
        created_at: T0,
        user_id: owner.id,
        provider: provider.to_owned(),
        subject: subject.to_owned(),
    }
}

/// A user's memberships among the groups of one source are replaced in one
/// step; those of other sources stay.
pub async fn groups_of_a_source<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let by = identity(&ada, "corp", "ada-1");
    store.insert_identity(&by).await.unwrap();
    let local = group("local-team");
    let from = |name: &str, source: &str| Group {
        source: source.to_owned(),
        ..group(name)
    };
    let analysts = from("analysts", "corp");
    let traders = from("traders", "corp");
    let other = from("partners", "other");
    for g in [&local, &analysts, &traders, &other] {
        store.insert_group(g).await.unwrap();
    }
    assert_eq!(
        store.group(analysts.id).await.unwrap(),
        Some(analysts.clone())
    );
    assert!(local.is_local() && !analysts.is_local());
    store.add_group_member(local.id, ada.id, T0).await.unwrap();
    store.add_group_member(other.id, ada.id, T0).await.unwrap();

    let names = |groups: Vec<Group>| groups.into_iter().map(|g| g.name).collect::<Vec<_>>();
    store
        .set_groups_of_user_from(
            ada.id,
            "corp",
            by.id,
            &[analysts.id, traders.id, analysts.id],
            T0 + 1,
        )
        .await
        .unwrap();
    assert_eq!(
        names(store.list_groups_of_user(ada.id).await.unwrap()),
        ["analysts", "local-team", "partners", "traders"]
    );
    store
        .set_groups_of_user_from(ada.id, "corp", by.id, &[traders.id], T0 + 2)
        .await
        .unwrap();
    assert_eq!(
        names(store.list_groups_of_user(ada.id).await.unwrap()),
        ["local-team", "partners", "traders"]
    );

    // A group of another source, and a group that does not exist, are
    // refused, and nothing changes.
    for wrong in [local.id, other.id, GroupId::new()] {
        assert_eq!(
            store
                .set_groups_of_user_from(ada.id, "corp", by.id, &[analysts.id, wrong], T0 + 3)
                .await,
            Err(StoreError::Conflict)
        );
    }
    assert_eq!(
        names(store.list_groups_of_user(ada.id).await.unwrap()),
        ["local-team", "partners", "traders"]
    );

    // The empty list removes every membership of the source, and no other.
    store
        .set_groups_of_user_from(ada.id, "corp", by.id, &[], T0 + 4)
        .await
        .unwrap();
    assert_eq!(
        names(store.list_groups_of_user(ada.id).await.unwrap()),
        ["local-team", "partners"]
    );

    // Nor is anything written for an identity that is gone, that is another
    // user's, or that is of another provider.
    let bob = user("bob");
    store.insert_user(&bob).await.unwrap();
    let of_bob = identity(&bob, "corp", "bob-1");
    let elsewhere = identity(&ada, "other", "ada-1");
    let gone = identity(&ada, "corp", "ada-2");
    for i in [&of_bob, &elsewhere, &gone] {
        store.insert_identity(i).await.unwrap();
    }
    store.delete_identity(gone.id).await.unwrap();
    for wrong in [gone.id, of_bob.id, elsewhere.id] {
        for wanted in [vec![traders.id], vec![]] {
            let set = store.set_groups_of_user_from(ada.id, "corp", wrong, &wanted, T0 + 5);
            assert_eq!(set.await, Err(StoreError::Conflict), "{wanted:?}");
        }
    }
    assert_eq!(
        names(store.list_groups_of_user(ada.id).await.unwrap()),
        ["local-team", "partners"]
    );

    // The source is stored with an update.
    let moved = store
        .update_group(&Group {
            source: "corp".to_owned(),
            ..local.clone()
        })
        .await
        .unwrap();
    assert_eq!(store.group(local.id).await.unwrap(), Some(moved));
}

/// With a user's last identity of a provider go its memberships of that
/// provider's groups, and no others.
pub async fn the_last_identity_takes_its_groups<S: Store>(store: &S) {
    let (ada, bob) = (user("ada"), user("bob"));
    store.insert_user(&ada).await.unwrap();
    store.insert_user(&bob).await.unwrap();
    let mut groups = Vec::new();
    for (name, source) in [
        ("analysts", "corp"),
        ("traders", "corp"),
        ("partners", "other"),
        ("local-team", LOCAL_SOURCE),
    ] {
        let g = Group {
            source: source.to_owned(),
            ..group(name)
        };
        store.insert_group(&g).await.unwrap();
        groups.push(g);
    }
    let mut identities = Vec::new();
    for (owner, provider, subject) in [
        (&ada, "corp", "ada-1"),
        (&ada, "corp", "ada-2"),
        (&ada, "other", "ada-1"),
        (&bob, "corp", "bob-1"),
    ] {
        let identity = identity(owner, provider, subject);
        store.insert_identity(&identity).await.unwrap();
        identities.push(identity.id);
    }
    for g in &groups {
        for u in [&ada, &bob] {
            store.add_group_member(g.id, u.id, T0).await.unwrap();
        }
    }
    let names = async |u: &User| {
        let groups = store.list_groups_of_user(u.id).await.unwrap();
        groups.into_iter().map(|g| g.name).collect::<Vec<_>>()
    };
    const ALL: [&str; 4] = ["analysts", "local-team", "partners", "traders"];

    // An identity that does not exist takes nothing, and neither does one
    // beside which the provider has another. The answer names what goes.
    let remove = async |id| store.delete_identity(id).await.unwrap();
    assert!(remove(IdentityId::new()).await.is_empty());
    assert!(remove(identities[0]).await.is_empty());
    assert_eq!(names(&ada).await, ALL);
    // The last one does, although another provider's is left and somebody
    // else has one of this provider.
    assert_eq!(remove(identities[1]).await, ["analysts", "traders"]);
    assert_eq!(names(&ada).await, ["local-team", "partners"]);
    assert!(remove(identities[1]).await.is_empty());
    assert_eq!(remove(identities[2]).await, ["partners"]);
    assert_eq!(names(&ada).await, ["local-team"]);
    assert!(store.list_identities(ada.id).await.unwrap().is_empty());
    assert_eq!(names(&bob).await, ALL);
    assert_eq!(store.list_identities(bob.id).await.unwrap().len(), 1);
}

/// What is recorded about a provider is recorded once.
pub async fn provider_records<S: Store>(store: &S) {
    assert_eq!(store.provider_record("corp").await.unwrap(), None);
    let first = store
        .record_provider("corp", "https://id.example.com", T0)
        .await
        .unwrap();
    assert_eq!(first.issuer, "https://id.example.com");
    assert_eq!(first.created_at, T0);
    // A second recording changes nothing and answers with the first.
    let again = store
        .record_provider("corp", "https://elsewhere.example.com", T0 + 1)
        .await
        .unwrap();
    assert_eq!(again, first);
    assert_eq!(
        store.provider_record("corp").await.unwrap(),
        Some(first.clone())
    );
    let other = store
        .record_provider("azure", "https://login.example.net", T0 + 2)
        .await
        .unwrap();
    assert_eq!(store.list_provider_records().await.unwrap(), [other, first]);
}

/// Device codes are started within limits, and no more than they allow.
pub async fn device_code_starts<S: Store>(store: &S) {
    // A start within limits: per network since a time, and for everyone
    // that is pending.
    let limit = DeviceStartLimit {
        since: T0,
        max_from_net: 2,
        max_pending_from_net: 10,
        max_pending_from_prefix: 10,
        max_pending: 3,
        may_evict: true,
    };
    // A code of the network `net`, created `at` after the first. Each
    // network here is the only one of its wider network.
    let from = |device: &str, user: &str, net: &str, at: i64| DeviceCode {
        client_net: net.to_owned(),
        client_prefix: format!("{net} (wider)"),
        created_at: T0 + at,
        ..device_code(device, user)
    };
    const STORED: DeviceStart = DeviceStart::Stored { evicted: 0 };
    // One code of this network exists; the second is the last.
    let first = from("device-1", "user-1", "192.0.2.7", 0);
    store.insert_device_code(&first).await.unwrap();
    assert_eq!(
        store
            .start_device_code(&from("device-s1", "user-s1", "192.0.2.7", 1), T0, limit)
            .await
            .unwrap(),
        STORED
    );
    let refused = from("device-s2", "user-s2", "192.0.2.7", 2);
    assert_eq!(
        store.start_device_code(&refused, T0, limit).await.unwrap(),
        DeviceStart::TooManyFromNet
    );
    assert_eq!(store.device_code(refused.id).await.unwrap(), None);
    // Codes from before `since` do not count.
    let later = DeviceStartLimit {
        since: T0 + 3,
        ..limit
    };
    assert_eq!(
        store
            .start_device_code(&from("device-s3", "user-s3", "192.0.2.7", 2), T0, later)
            .await
            .unwrap(),
        STORED
    );
    // But they count while they are pending, however old they are.
    let narrow = DeviceStartLimit {
        max_pending_from_net: 3,
        ..later
    };
    let refused = from("device-s2", "user-s2", "192.0.2.7", 2);
    assert_eq!(
        store.start_device_code(&refused, T0, narrow).await.unwrap(),
        DeviceStart::TooManyFromNet
    );
    assert_eq!(store.device_code(refused.id).await.unwrap(), None);
    // Three are pending now, all of one network. Another network starts
    // one all the same: the oldest of those three expires for it.
    let newcomer = from("device-s4", "user-s4", "2001:db8::/64", 5);
    assert_eq!(
        store
            .start_device_code(&newcomer, T0 + 5, limit)
            .await
            .unwrap(),
        DeviceStart::Stored { evicted: 1 }
    );
    let gone = store.device_code(first.id).await.unwrap().unwrap();
    assert_eq!(gone.state, DeviceCodeState::Pending);
    assert_eq!(gone.expires_at, T0 + 5);
    assert_eq!(gone.revision, first.revision + 1);
    assert_eq!(
        store
            .poll_device_code("device-1", T0 + 5, 5_000)
            .await
            .unwrap(),
        DevicePoll::Expired
    );
    assert_eq!(
        store.device_code(newcomer.id).await.unwrap(),
        Some(newcomer.clone())
    );
    // The network with the most pending codes makes room, not the one
    // with the oldest code: a newcomer's one code outlasts the many of
    // another. Here `192.0.2.7` has two, the newcomer of before one.
    let third = from("device-s5", "user-s5", "198.51.100.1", 6);
    assert_eq!(
        store
            .start_device_code(&third, T0 + 6, limit)
            .await
            .unwrap(),
        DeviceStart::Stored { evicted: 1 }
    );
    let pending_of = async |net: &str| {
        let mut pending = Vec::new();
        for user in [
            "user-1", "user-s1", "user-s3", "user-s4", "user-s5", "user-s6",
        ] {
            if let Some(code) = store.device_code_by_user_code(user).await.unwrap()
                && code.client_net == net
                && code.expires_at > T0 + 7
            {
                pending.push(code.device_code_hash);
            }
        }
        pending
    };
    assert_eq!(pending_of("192.0.2.7").await, ["device-s3"]);
    assert_eq!(pending_of("2001:db8::/64").await, ["device-s4"]);
    assert_eq!(pending_of("198.51.100.1").await, ["device-s5"]);
    // When every network has as many, the one with the oldest code makes
    // room.
    let fourth = from("device-s6", "user-s6", "203.0.113.5", 7);
    assert_eq!(
        store
            .start_device_code(&fourth, T0 + 7, limit)
            .await
            .unwrap(),
        DeviceStart::Stored { evicted: 1 }
    );
    assert_eq!(pending_of("192.0.2.7").await, [""; 0]);
    assert_eq!(pending_of("203.0.113.5").await, ["device-s6"]);
    // A code that made room still counts for its network's starts.
    assert_eq!(
        store
            .start_device_code(&from("device-s7", "user-s7", "192.0.2.7", 7), T0 + 7, limit)
            .await
            .unwrap(),
        DeviceStart::TooManyFromNet
    );
    // Expired codes are not pending: nothing makes room for this one.
    assert_eq!(
        store
            .start_device_code(
                &DeviceCode {
                    expires_at: T0 + 1_200_000,
                    ..from("device-s8", "user-s8", "2001:db8::/64", 600_010)
                },
                T0 + 600_010,
                limit
            )
            .await
            .unwrap(),
        STORED
    );
    // A hash that is taken is reported, as for a plain insert.
    assert_eq!(
        store
            .start_device_code(
                &from("device-s8", "user-s9", "198.51.100.1", 600_010),
                T0 + 600_010,
                limit
            )
            .await,
        Err(StoreError::NameTaken)
    );

    // The wider network. Later, when every code of above has expired.
    let later = T0 + 2_000_000;
    let wide = DeviceStartLimit {
        since: later,
        max_from_net: 10,
        max_pending_from_net: 10,
        max_pending_from_prefix: 2,
        max_pending: 3,
        may_evict: true,
    };
    let of = |name: &str, net: &str, prefix: &str, at: i64| DeviceCode {
        client_net: net.to_owned(),
        client_prefix: prefix.to_owned(),
        created_at: later + at,
        updated_at: later + at,
        expires_at: later + at + 600_000,
        ..device_code(&format!("device-{name}"), &format!("user-{name}"))
    };
    let start = async |code: &DeviceCode, limit: DeviceStartLimit| {
        store
            .start_device_code(code, code.created_at, limit)
            .await
            .unwrap()
    };
    // Codes of many networks of one prefix count together.
    let w1 = of("w1", "192.0.2.1", "192.0.2.0/24", 0);
    assert_eq!(start(&w1, wide).await, STORED);
    let w2 = of("w2", "192.0.2.2", "192.0.2.0/24", 1);
    assert_eq!(start(&w2, wide).await, STORED);
    let w3 = of("w3", "192.0.2.3", "192.0.2.0/24", 2);
    assert_eq!(start(&w3, wide).await, DeviceStart::TooManyFromNet);
    assert_eq!(store.device_code(w3.id).await.unwrap(), None);
    // Every place is taken now. The prefix with the most pending codes
    // makes room, although each of its networks has only one.
    let w4 = of("w4", "198.51.100.1", "198.51.100.0/24", 3);
    assert_eq!(start(&w4, wide).await, STORED);
    let w5 = of("w5", "203.0.113.1", "203.0.113.0/24", 4);
    assert_eq!(start(&w5, wide).await, DeviceStart::Stored { evicted: 1 });
    assert_eq!(
        store.device_code(w1.id).await.unwrap().unwrap().expires_at,
        later + 4
    );
    for kept in [&w2, &w4, &w5] {
        assert_eq!(
            store.device_code(kept.id).await.unwrap().as_ref(),
            Some(kept)
        );
    }
    // When no code may make room, the start is busy, nothing is stored
    // and no code expires.
    let w6 = of("w6", "2001:db8:5::/64", "2001:db8:5::/48", 5);
    let shut = DeviceStartLimit {
        may_evict: false,
        ..wide
    };
    assert_eq!(start(&w6, shut).await, DeviceStart::Busy);
    assert_eq!(store.device_code(w6.id).await.unwrap(), None);
    for kept in [&w2, &w4, &w5] {
        assert_eq!(
            store.device_code(kept.id).await.unwrap().as_ref(),
            Some(kept)
        );
    }
    // Once the codes have expired there is room, and no code needs to
    // make it.
    let w7 = of("w7", "2001:db8:6::/64", "2001:db8:6::/48", 700_000);
    assert_eq!(start(&w7, shut).await, STORED);
}

/// Device codes: stored, decided once, handed out once.
pub async fn device_codes<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    const INTERVAL: i64 = 5_000;

    let code = device_code("device-1", "user-1");
    store.insert_device_code(&code).await.unwrap();
    store.insert_device_code(&code).await.unwrap();
    assert_eq!(
        store.device_code(code.id).await.unwrap(),
        Some(code.clone())
    );
    assert_eq!(
        store.device_code_by_user_code("user-1").await.unwrap(),
        Some(code.clone())
    );
    assert_eq!(
        store.device_code_by_user_code("user-9").await.unwrap(),
        None
    );
    // Each hash is unique.
    assert_eq!(
        store
            .insert_device_code(&device_code("device-1", "user-2"))
            .await,
        Err(StoreError::NameTaken)
    );
    assert_eq!(
        store
            .insert_device_code(&device_code("device-2", "user-1"))
            .await,
        Err(StoreError::NameTaken)
    );
    // Polling: unknown, pending, too soon.
    assert_eq!(
        store
            .poll_device_code("nothing", T0, INTERVAL)
            .await
            .unwrap(),
        DevicePoll::Unknown
    );
    assert_eq!(
        store
            .poll_device_code("device-1", T0 + 1_000, INTERVAL)
            .await
            .unwrap(),
        DevicePoll::Pending
    );
    assert_eq!(
        store
            .poll_device_code("device-1", T0 + 2_000, INTERVAL)
            .await
            .unwrap(),
        DevicePoll::TooSoon
    );
    // The poll that came too soon counts: the next is measured from it.
    assert_eq!(
        store
            .poll_device_code("device-1", T0 + 6_500, INTERVAL)
            .await
            .unwrap(),
        DevicePoll::TooSoon
    );
    assert_eq!(
        store
            .poll_device_code("device-1", T0 + 11_500, INTERVAL)
            .await
            .unwrap(),
        DevicePoll::Pending
    );

    // Approval narrows the scopes; a second decision finds nothing.
    let granted = vec!["read".to_owned()];
    let approved = store
        .decide_device_code(
            code.id,
            ada.id,
            Some(&granted),
            Some(T0 + 11_000),
            T0 + 12_000,
        )
        .await
        .unwrap()
        .expect("a pending code is decided");
    assert_eq!(approved.state, DeviceCodeState::Approved);
    assert_eq!(approved.signed_in_at, Some(T0 + 11_000));
    assert!(!approved.fresh);
    assert_eq!(approved.user_id, Some(ada.id));
    assert_eq!(approved.scopes, granted);
    assert_eq!(
        store
            .decide_device_code(code.id, ada.id, None, None, T0 + 12_001)
            .await
            .unwrap(),
        None
    );
    // An approved code polled too soon is not handed out, and not lost.
    assert_eq!(
        store
            .poll_device_code("device-1", T0 + 13_000, INTERVAL)
            .await
            .unwrap(),
        DevicePoll::TooSoon
    );
    match store
        .poll_device_code("device-1", T0 + 18_000, INTERVAL)
        .await
        .unwrap()
    {
        DevicePoll::Granted(row) => {
            assert_eq!(row.id, code.id);
            assert_eq!(row.user_id, Some(ada.id));
            assert_eq!(row.scopes, granted);
            assert_eq!(row.state, DeviceCodeState::Used);
            assert_eq!(row.signed_in_at, Some(T0 + 11_000));
            assert_eq!(store.device_code(code.id).await.unwrap(), Some(*row));
        }
        other => panic!("expected the grant, got {other:?}"),
    }
    // Once only.
    assert_eq!(
        store
            .poll_device_code("device-1", T0 + 30_000, INTERVAL)
            .await
            .unwrap(),
        DevicePoll::Unknown
    );

    // Denial.
    let denied = DeviceCode {
        fresh: true,
        ..device_code("device-3", "user-3")
    };
    store.insert_device_code(&denied).await.unwrap();
    // A denial keeps no sign-in time, whatever it is given.
    let row = store
        .decide_device_code(denied.id, ada.id, None, Some(T0), T0 + 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.state, DeviceCodeState::Denied);
    assert!(row.fresh);
    assert_eq!(row.signed_in_at, None);
    assert_eq!(row.scopes, denied.scopes);
    assert_eq!(
        store
            .poll_device_code("device-3", T0 + 2, INTERVAL)
            .await
            .unwrap(),
        DevicePoll::Denied
    );

    // Expiry: no decision, no token; and the row goes with the sweep.
    let late = device_code("device-4", "user-4");
    store.insert_device_code(&late).await.unwrap();
    assert_eq!(
        store
            .decide_device_code(late.id, ada.id, Some(&granted), None, late.expires_at)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .poll_device_code("device-4", late.expires_at, INTERVAL)
            .await
            .unwrap(),
        DevicePoll::Expired
    );
    assert_eq!(store.delete_expired_device_codes(T0).await.unwrap(), 0);
    assert_eq!(
        store
            .delete_expired_device_codes(late.expires_at)
            .await
            .unwrap(),
        3
    );
    assert_eq!(store.device_code(late.id).await.unwrap(), None);

    // The approvals of one user that no poll has taken go; the user's
    // pending, denied and used codes, and another user's approval, stay.
    let bob = user("bob-d");
    store.insert_user(&bob).await.unwrap();
    let approved_ada = device_code("device-6", "user-6");
    let approved_bob = device_code("device-7", "user-7");
    let pending = device_code("device-8", "user-8");
    let denied = device_code("device-9", "user-9");
    let used = device_code("device-10", "user-10");
    for code in [&approved_ada, &approved_bob, &pending, &denied, &used] {
        store.insert_device_code(code).await.unwrap();
    }
    for (code, owner) in [(&approved_ada, &ada), (&approved_bob, &bob), (&used, &ada)] {
        store
            .decide_device_code(code.id, owner.id, Some(&granted), None, T0 + 1)
            .await
            .unwrap()
            .unwrap();
    }
    store
        .decide_device_code(denied.id, ada.id, None, None, T0 + 1)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        store
            .poll_device_code("device-10", T0 + 2, 0)
            .await
            .unwrap(),
        DevicePoll::Granted(_)
    ));
    assert_eq!(
        store
            .delete_approved_device_codes_of_user(ada.id)
            .await
            .unwrap(),
        1
    );
    assert_eq!(store.device_code(approved_ada.id).await.unwrap(), None);
    assert_eq!(
        store.poll_device_code("device-6", T0 + 3, 0).await.unwrap(),
        DevicePoll::Unknown
    );
    for kept in [&approved_bob, &pending, &denied, &used] {
        assert!(store.device_code(kept.id).await.unwrap().is_some());
    }
    assert_eq!(
        store
            .delete_approved_device_codes_of_user(ada.id)
            .await
            .unwrap(),
        0
    );

    // Deleting the user who decided deletes the code.
    let last = device_code("device-5", "user-5");
    store.insert_device_code(&last).await.unwrap();
    store
        .decide_device_code(last.id, ada.id, Some(&granted), None, T0 + 1)
        .await
        .unwrap()
        .unwrap();
    store.delete_user(ada.id, ada.revision).await.unwrap();
    assert_eq!(store.device_code(last.id).await.unwrap(), None);
}

pub async fn tokens<S: Store>(store: &S) {
    let ada = user("ada");
    let bob = user("bob");
    store.insert_user(&ada).await.unwrap();
    store.insert_user(&bob).await.unwrap();

    let mut first = token(&ada, "hash-1");
    first.scopes = vec!["admin".to_owned(), "it's \"quoted\"".to_owned()];
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let mut second = token(&ada, "hash-2");
    second.expires_at = T0 + 5000;
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let third = token(&bob, "hash-3");
    for t in [&first, &second, &third, &first] {
        store.insert_token(t).await.unwrap();
    }
    assert_eq!(store.token(first.id).await.unwrap(), Some(first.clone()));
    assert_eq!(
        store.token_by_hash("hash-2").await.unwrap(),
        Some(second.clone())
    );
    assert_eq!(store.token_by_hash("hash-0").await.unwrap(), None);
    assert_eq!(store.token(TokenId::new()).await.unwrap(), None);
    assert_eq!(
        store.list_tokens(Some(ada.id)).await.unwrap(),
        [first.clone(), second.clone()]
    );
    assert_eq!(
        store.list_tokens(None).await.unwrap(),
        [first.clone(), second.clone(), third.clone()]
    );

    // A hash is unique, and a token belongs to an account that exists.
    assert_eq!(
        store.insert_token(&token(&bob, "hash-1")).await,
        Err(StoreError::NameTaken)
    );
    assert_eq!(
        store.insert_token(&token(&user("ghost"), "hash-9")).await,
        Err(StoreError::InUse)
    );

    // A use is recorded, never moves back, and leaves the revision.
    store.touch_token(first.id, T0 + 50).await.unwrap();
    store.touch_token(first.id, T0 + 20).await.unwrap();
    store.touch_token(TokenId::new(), T0 + 20).await.unwrap();
    let touched = store.token(first.id).await.unwrap().unwrap();
    assert_eq!(touched.last_used_at, Some(T0 + 50));
    assert_eq!(touched.revision, 1);

    // A token expires at `expires_at`, not before.
    assert_eq!(store.delete_expired_tokens(T0 + 999).await.unwrap(), 0);
    assert_eq!(store.delete_expired_tokens(T0 + 1000).await.unwrap(), 2);
    assert_eq!(store.list_tokens(None).await.unwrap(), vec![second.clone()]);

    store.delete_token(second.id).await.unwrap();
    store.delete_token(second.id).await.unwrap();
    assert_eq!(store.token_by_hash("hash-2").await.unwrap(), None);

    // All tokens of one user go at once, and nobody else's.
    let fourth = token(&ada, "hash-4");
    let fifth = token(&ada, "hash-5");
    let sixth = token(&bob, "hash-6");
    for t in [&fourth, &fifth, &sixth] {
        store.insert_token(t).await.unwrap();
    }
    assert_eq!(
        store
            .delete_credentials_of_user(ada.id)
            .await
            .unwrap()
            .tokens,
        2
    );
    assert_eq!(
        store
            .delete_credentials_of_user(ada.id)
            .await
            .unwrap()
            .tokens,
        0
    );
    assert_eq!(store.list_tokens(None).await.unwrap(), vec![sixth]);
}

pub async fn login_attempts<S: Store>(store: &S) {
    let home: IpAddr = "2001:db8::1".parse().unwrap();
    let cafe: IpAddr = "192.0.2.7".parse().unwrap();
    // The name is whatever was typed: no account need exist.
    let name = "Ada'; DROP TABLE users; --";
    assert_eq!(store.login_attempt(name, home).await.unwrap(), None);

    let new = LoginAttempt {
        created_at: T0,
        updated_at: T0,
        revision: 0,
        user_name: name.to_owned(),
        client_addr: home,
        failures: 1,
        next_allowed_at: T0,
    };
    let first = store.put_login_attempt(&new).await.unwrap();
    assert_eq!(first.revision, 1);
    assert_eq!(first.failures, 1);
    assert_eq!(
        store.login_attempt(name, home).await.unwrap(),
        Some(first.clone())
    );
    // A second writer that also saw no row is told to read again.
    assert_eq!(
        store.put_login_attempt(&new).await,
        Err(StoreError::Conflict)
    );

    let mut more = first.clone();
    more.failures = 6;
    more.next_allowed_at = T0 + 2000;
    more.updated_at = T0 + 10;
    let second = store.put_login_attempt(&more).await.unwrap();
    assert_eq!((second.revision, second.failures), (2, 6));
    assert_eq!((second.created_at, second.updated_at), (T0, T0 + 10));
    assert_eq!(
        store.put_login_attempt(&more).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store.login_attempt(name, home).await.unwrap(),
        Some(second.clone())
    );

    // Counts are per name and per address.
    let elsewhere = LoginAttempt {
        client_addr: cafe,
        next_allowed_at: T0 + 100,
        ..new.clone()
    };
    store.put_login_attempt(&elsewhere).await.unwrap();
    let other_name = LoginAttempt {
        user_name: "bob".to_owned(),
        next_allowed_at: T0 + 9000,
        ..new.clone()
    };
    store.put_login_attempt(&other_name).await.unwrap();
    assert_eq!(
        store.login_attempt(name, home).await.unwrap(),
        Some(second.clone())
    );

    // Rows whose delay has passed are deleted, and only those.
    assert_eq!(
        store.delete_passed_login_attempts(T0 + 99).await.unwrap(),
        0
    );
    assert_eq!(
        store.delete_passed_login_attempts(T0 + 2000).await.unwrap(),
        2
    );
    assert_eq!(store.login_attempt(name, home).await.unwrap(), None);
    assert!(store.login_attempt("bob", home).await.unwrap().is_some());

    // A successful sign-in clears the count.
    store.delete_login_attempt("bob", home).await.unwrap();
    store.delete_login_attempt("bob", home).await.unwrap();
    assert_eq!(store.login_attempt("bob", home).await.unwrap(), None);
}

/// An attempt is counted before it is checked, and refused while a delay
/// runs.
pub async fn reserved_login_attempts<S: Store>(store: &S) {
    let home: IpAddr = "2001:db8::1".parse().unwrap();
    let cafe: IpAddr = "192.0.2.7".parse().unwrap();
    let policy = AttemptPolicy {
        free_failures: 3,
        first_delay: 1000,
        max_delay: 3000,
    };
    let allowed = |r: LoginReservation| match r {
        LoginReservation::Allowed(row) => row,
        LoginReservation::Refused(row) => panic!("refused: {row:?}"),
    };
    let refused = |r: LoginReservation| match r {
        LoginReservation::Refused(row) => row,
        LoginReservation::Allowed(row) => panic!("allowed: {row:?}"),
    };

    // The free attempts pass at one moment, each counted.
    for n in 1..=3 {
        let row = allowed(
            store
                .reserve_login_attempt("ada", home, T0, policy)
                .await
                .unwrap(),
        );
        assert_eq!((row.failures, row.revision), (n, n));
        assert_eq!(row.created_at, T0);
    }
    // The last free attempt started the first delay.
    let stored = store.login_attempt("ada", home).await.unwrap().unwrap();
    assert_eq!(stored.next_allowed_at, T0 + 1000);
    // During the delay an attempt is refused and changes nothing.
    let row = refused(
        store
            .reserve_login_attempt("ada", home, T0 + 999, policy)
            .await
            .unwrap(),
    );
    assert_eq!(row, stored);
    assert_eq!(
        store.login_attempt("ada", home).await.unwrap(),
        Some(stored)
    );
    // Other names and other addresses are not delayed by it.
    allowed(
        store
            .reserve_login_attempt("ada", cafe, T0, policy)
            .await
            .unwrap(),
    );
    allowed(
        store
            .reserve_login_attempt("bob", home, T0, policy)
            .await
            .unwrap(),
    );

    // When the delay has passed one attempt passes, and the delay doubles
    // up to the longest.
    let row = allowed(
        store
            .reserve_login_attempt("ada", home, T0 + 1000, policy)
            .await
            .unwrap(),
    );
    assert_eq!((row.failures, row.next_allowed_at), (4, T0 + 3000));
    refused(
        store
            .reserve_login_attempt("ada", home, T0 + 2999, policy)
            .await
            .unwrap(),
    );
    let row = allowed(
        store
            .reserve_login_attempt("ada", home, T0 + 3000, policy)
            .await
            .unwrap(),
    );
    assert_eq!((row.failures, row.next_allowed_at), (5, T0 + 6000));
    assert_eq!((row.created_at, row.updated_at), (T0, T0 + 3000));

    // Clearing the count, as a success does, gives the free attempts back.
    store.delete_login_attempt("ada", home).await.unwrap();
    let row = allowed(
        store
            .reserve_login_attempt("ada", home, T0 + 3001, policy)
            .await
            .unwrap(),
    );
    assert_eq!((row.failures, row.next_allowed_at), (1, T0 + 3001));
}

pub async fn sessions<S: Store>(store: &S) {
    let ada = user("ada");
    let bob = user("bob");
    store.insert_user(&ada).await.unwrap();
    store.insert_user(&bob).await.unwrap();
    let sales = space("sales", &ada);
    let api = space("api-1", &ada);
    store.insert_space(&sales).await.unwrap();
    store.insert_space(&api).await.unwrap();

    let laptop = session(&ada, "s-laptop");
    let phone = session(&ada, "s-phone");
    let mut old = session(&ada, "s-old");
    old.expires_at = T0 + 10;
    let bobs = session(&bob, "s-bob");
    for s in [&laptop, &phone, &old, &bobs, &laptop] {
        store.insert_session(s).await.unwrap();
    }
    assert_eq!(
        store.session(laptop.id).await.unwrap(),
        Some(laptop.clone())
    );
    assert_eq!(
        store.session_by_hash("s-phone").await.unwrap(),
        Some(phone.clone())
    );
    assert_eq!(store.session_by_hash("s-none").await.unwrap(), None);
    // A user's sessions, newest first and by id within a moment; no one else's.
    let mut want = [&laptop, &phone, &old].map(|s| s.id.to_string());
    want.sort_by(|a, b| b.cmp(a));
    let listed = store.sessions_of_user(ada.id).await.unwrap();
    assert_eq!(
        listed.iter().map(|s| s.id.to_string()).collect::<Vec<_>>(),
        want
    );
    assert_eq!(
        store.sessions_of_user(bob.id).await.unwrap(),
        vec![bobs.clone()]
    );
    assert!(
        store
            .sessions_of_user(UserId::new())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(store.session(SessionId::new()).await.unwrap(), None);
    assert_eq!(
        store.insert_session(&session(&bob, "s-laptop")).await,
        Err(StoreError::NameTaken)
    );
    assert_eq!(
        store.insert_session(&session(&user("ghost"), "s-x")).await,
        Err(StoreError::InUse)
    );

    // A use moves the session's times forward; a late one changes nothing.
    store
        .touch_session(laptop.id, T0 + 100, T0 + 1100)
        .await
        .unwrap();
    store
        .touch_session(laptop.id, T0 + 50, T0 + 1050)
        .await
        .unwrap();
    let touched = store.session(laptop.id).await.unwrap().unwrap();
    assert_eq!(
        (touched.last_seen_at, touched.expires_at, touched.revision),
        (T0 + 100, T0 + 1100, 1)
    );

    // Content sessions and codes hang on a session and a space.
    let on_sales = content_session(store, &laptop, &sales, "c-laptop-sales").await;
    let on_api = content_session(store, &laptop, &api, "c-laptop-api").await;
    let mut short = content_session(store, &phone, &sales, "c-phone-sales").await;
    short.expires_at = T0 + 10;
    let from_old = content_session(store, &old, &sales, "c-old-sales").await;
    let bobs_content = content_session(store, &bobs, &sales, "c-bob-sales").await;
    for c in [
        &on_sales,
        &on_api,
        &short,
        &from_old,
        &bobs_content,
        &on_api,
    ] {
        store.insert_content_session(c).await.unwrap();
    }
    assert_eq!(
        store.content_session_by_hash("c-laptop-api").await.unwrap(),
        Some(on_api.clone())
    );
    assert_eq!(store.content_session_by_hash("c-none").await.unwrap(), None);
    assert_eq!(
        store
            .insert_content_session(&content_session(store, &bobs, &api, "c-laptop-api").await)
            .await,
        Err(StoreError::NameTaken)
    );
    let mut dangling = content_session(store, &laptop, &sales, "c-dangling").await;
    dangling.session_id = SessionId::new();
    assert_eq!(
        store.insert_content_session(&dangling).await,
        Err(StoreError::InUse)
    );

    let code = auth_code(&laptop, &sales, "code-1");
    let mut stale = auth_code(&old, &sales, "code-old");
    stale.expires_at = T0 + 10;
    let phone_code = auth_code(&phone, &api, "code-phone");
    for c in [&code, &stale, &phone_code, &code] {
        store.insert_auth_code(c).await.unwrap();
    }
    assert_eq!(
        store.auth_code_by_hash("code-1").await.unwrap(),
        Some(code.clone())
    );
    assert_eq!(store.auth_code_by_hash("code-0").await.unwrap(), None);
    assert_eq!(
        store
            .insert_auth_code(&auth_code(&bobs, &api, "code-1"))
            .await,
        Err(StoreError::NameTaken)
    );

    // A code is used once, and only before it expires.
    assert_eq!(store.use_auth_code("code-0", T0).await.unwrap(), None);
    assert_eq!(
        store.use_auth_code("code-old", T0 + 10).await.unwrap(),
        None
    );
    assert_eq!(
        store.auth_code_by_hash("code-old").await.unwrap(),
        Some(stale.clone())
    );
    let used = store
        .use_auth_code("code-1", T0 + 5)
        .await
        .unwrap()
        .expect("an unused code is given out");
    assert_eq!((used.used_at, used.revision), (Some(T0 + 5), 2));
    assert_eq!((used.id, used.space_id), (code.id, sales.id));
    assert_eq!(store.use_auth_code("code-1", T0 + 6).await.unwrap(), None);
    assert_eq!(
        store.auth_code_by_hash("code-1").await.unwrap(),
        Some(used.clone())
    );

    // The hourly clean-up: what expired goes, with what hangs on it.
    assert_eq!(store.delete_expired_auth_codes(T0 + 9).await.unwrap(), 0);
    assert_eq!(
        store.delete_expired_content_sessions(T0 + 9).await.unwrap(),
        0
    );
    assert_eq!(store.delete_expired_sessions(T0 + 9).await.unwrap(), 0);
    assert_eq!(
        store
            .delete_expired_content_sessions(T0 + 10)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .content_session_by_hash("c-phone-sales")
            .await
            .unwrap(),
        None
    );
    // The expired session takes its code and content session with it.
    assert_eq!(store.delete_expired_sessions(T0 + 10).await.unwrap(), 1);
    assert_eq!(store.session(old.id).await.unwrap(), None);
    assert_eq!(store.auth_code_by_hash("code-old").await.unwrap(), None);
    assert_eq!(
        store.content_session_by_hash("c-old-sales").await.unwrap(),
        None
    );
    assert_eq!(store.delete_expired_auth_codes(T0 + 10).await.unwrap(), 0);
    assert_eq!(
        store.delete_expired_auth_codes(T0 + 60_000).await.unwrap(),
        2
    );
    store.insert_auth_code(&code).await.unwrap();
    store.insert_auth_code(&phone_code).await.unwrap();

    // A change of a space's access ends its content sessions.
    assert_eq!(
        store
            .delete_content_sessions_of_space(api.id)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        store.content_session_by_hash("c-laptop-api").await.unwrap(),
        None
    );
    store.insert_content_session(&on_api).await.unwrap();

    // A password change ends every session of the user but the one that
    // made it, with their content sessions and codes.
    assert_eq!(
        store
            .delete_sessions_of_user(ada.id, Some(laptop.id))
            .await
            .unwrap(),
        1
    );
    assert_eq!(store.session(phone.id).await.unwrap(), None);
    assert_eq!(store.auth_code_by_hash("code-phone").await.unwrap(), None);
    assert!(store.session(laptop.id).await.unwrap().is_some());
    assert!(store.auth_code_by_hash("code-1").await.unwrap().is_some());
    assert!(
        store
            .content_session_by_hash("c-laptop-sales")
            .await
            .unwrap()
            .is_some()
    );
    assert!(store.session(bobs.id).await.unwrap().is_some());

    // Disabling an account ends all of them.
    assert_eq!(
        store.delete_sessions_of_user(ada.id, None).await.unwrap(),
        1
    );
    assert_eq!(store.session(laptop.id).await.unwrap(), None);
    assert_eq!(store.auth_code_by_hash("code-1").await.unwrap(), None);
    assert_eq!(
        store
            .content_session_by_hash("c-laptop-sales")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store.content_session_by_hash("c-laptop-api").await.unwrap(),
        None
    );
    assert_eq!(
        store.delete_sessions_of_user(ada.id, None).await.unwrap(),
        0
    );

    // Signing out ends one session, with what hangs on it.
    store.delete_session(bobs.id).await.unwrap();
    store.delete_session(bobs.id).await.unwrap();
    assert_eq!(store.session_by_hash("s-bob").await.unwrap(), None);
    assert_eq!(
        store.content_session_by_hash("c-bob-sales").await.unwrap(),
        None
    );
}

pub async fn access_rules<S: Store>(store: &S) {
    let ada = user("ada");
    let bob = user("bob");
    let eve = user("eve");
    for u in [&ada, &bob, &eve] {
        store.insert_user(u).await.unwrap();
    }
    let staff = group("staff");
    store.insert_group(&staff).await.unwrap();
    store.add_group_member(staff.id, bob.id, T0).await.unwrap();
    let sales = space("sales", &ada);
    let api = space("api-1", &ada);
    store.insert_space(&sales).await.unwrap();
    store.insert_space(&api).await.unwrap();

    let rule = |space: SpaceId, principal, role| AccessRule {
        created_at: T0,
        space_id: space,
        principal,
        role,
        galaxy_bound: false,
    };
    let bob_views = rule(sales.id, Principal::User(bob.id), SpaceRole::Viewer);
    let staff_work = rule(
        sales.id,
        Principal::Group(staff.id),
        SpaceRole::Collaborator,
    );
    let eve_views_api = rule(api.id, Principal::User(eve.id), SpaceRole::Viewer);
    for r in [&bob_views, &staff_work, &eve_views_api, &bob_views] {
        store.put_access_rule(r).await.unwrap();
    }
    assert_eq!(
        store.list_access_rules(sales.id).await.unwrap(),
        [bob_views.clone(), staff_work.clone()]
    );
    assert_eq!(
        store.list_access_rules(api.id).await.unwrap(),
        vec![eve_views_api.clone()]
    );
    assert_eq!(store.list_access_rules(SpaceId::new()).await.unwrap(), []);

    // A rule is for a space that exists.
    assert_eq!(
        store
            .put_access_rule(&rule(
                SpaceId::new(),
                Principal::User(bob.id),
                SpaceRole::Viewer
            ))
            .await,
        Err(StoreError::InUse)
    );

    // A principal has one role in a space: putting again replaces it.
    let bob_owns = rule(sales.id, Principal::User(bob.id), SpaceRole::Owner);
    store.put_access_rule(&bob_owns).await.unwrap();
    assert_eq!(
        store.list_access_rules(sales.id).await.unwrap(),
        [bob_owns.clone(), staff_work.clone()]
    );

    // What a user may reach: rules naming the user, and the user's groups.
    let of_bob = store.list_access_rules_of_user(bob.id).await.unwrap();
    assert_eq!(of_bob, [bob_owns.clone(), staff_work.clone()]);
    assert_eq!(
        store.list_access_rules_of_user(eve.id).await.unwrap(),
        vec![eve_views_api.clone()]
    );
    assert_eq!(store.list_access_rules_of_user(ada.id).await.unwrap(), []);
    // A group's id does not act as a user's id.
    assert_eq!(
        store
            .list_access_rules_of_user(UserId::from_uuid(staff.id.as_uuid()))
            .await
            .unwrap(),
        []
    );

    store
        .delete_access_rule(sales.id, Principal::User(bob.id))
        .await
        .unwrap();
    store
        .delete_access_rule(sales.id, Principal::User(bob.id))
        .await
        .unwrap();
    assert_eq!(
        store.list_access_rules(sales.id).await.unwrap(),
        vec![staff_work.clone()]
    );

    // Replacing sets the whole list of one space, or nothing.
    let eve_works = rule(sales.id, Principal::User(eve.id), SpaceRole::Collaborator);
    store
        .replace_access_rules(sales.id, &[eve_works.clone(), bob_views.clone()])
        .await
        .unwrap();
    let mut expected = vec![eve_works.clone(), bob_views.clone()];
    expected.sort_by_key(|r| match r.principal {
        Principal::User(id) => id.to_string(),
        Principal::Group(id) => id.to_string(),
    });
    assert_eq!(store.list_access_rules(sales.id).await.unwrap(), expected);
    assert_eq!(
        store.list_access_rules(api.id).await.unwrap(),
        vec![eve_views_api.clone()]
    );
    assert_eq!(
        store
            .replace_access_rules(sales.id, std::slice::from_ref(&eve_views_api))
            .await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .replace_access_rules(sales.id, &[bob_views.clone(), bob_owns.clone()])
            .await,
        Ok(()),
        "the later rule of one principal wins"
    );
    assert_eq!(
        store.list_access_rules(sales.id).await.unwrap(),
        vec![bob_owns.clone()]
    );
    store.replace_access_rules(sales.id, &[]).await.unwrap();
    assert_eq!(store.list_access_rules(sales.id).await.unwrap(), []);
}

pub async fn secrets<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = space("sales", &ada);
    let api = space("api-1", &ada);
    store.insert_space(&sales).await.unwrap();
    store.insert_space(&api).await.unwrap();

    let set = |name: &str, bytes: &[u8]| SecretChange::Set {
        name: name.to_owned(),
        key_id: "key-1".to_owned(),
        ciphertext: bytes.to_vec(),
    };
    // Every change raises the space's secrets revision, and its revision.
    assert_eq!(
        store
            .change_secret(sales.id, &set("DB_URL", &[0, 255, 39, 0, 10]), T0 + 1)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        store
            .change_secret(sales.id, &set("API_KEY", b"abc"), T0 + 2)
            .await
            .unwrap(),
        2
    );
    let stored = store.space(sales.id).await.unwrap().unwrap();
    assert_eq!(
        (stored.secrets_revision, stored.revision, stored.updated_at),
        (2, 3, T0 + 2)
    );
    // A writer that read the space before the change cannot undo it.
    assert_eq!(store.update_space(&sales).await, Err(StoreError::Conflict));

    let db_url = store.secret(sales.id, "DB_URL").await.unwrap().unwrap();
    assert_eq!(db_url.ciphertext, [0, 255, 39, 0, 10]);
    assert_eq!(
        (db_url.revision, db_url.created_at, db_url.key_id.as_str()),
        (1, T0 + 1, "key-1")
    );
    let names: Vec<_> = store
        .list_secrets(sales.id)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, ["API_KEY", "DB_URL"]);
    assert_eq!(store.list_secrets(api.id).await.unwrap(), []);
    assert_eq!(store.secret(api.id, "DB_URL").await.unwrap(), None);

    // Setting a name again replaces its value.
    let rotated = SecretChange::Set {
        name: "DB_URL".to_owned(),
        key_id: "key-2".to_owned(),
        ciphertext: vec![7],
    };
    assert_eq!(
        store
            .change_secret(sales.id, &rotated, T0 + 3)
            .await
            .unwrap(),
        3
    );
    let db_url = store.secret(sales.id, "DB_URL").await.unwrap().unwrap();
    assert_eq!(
        (db_url.revision, db_url.created_at, db_url.updated_at),
        (2, T0 + 1, T0 + 3)
    );
    assert_eq!(
        (db_url.key_id.as_str(), db_url.ciphertext),
        ("key-2", vec![7])
    );
    assert_eq!(store.list_secrets(sales.id).await.unwrap().len(), 2);

    // Deleting a secret that is not there fails and raises nothing.
    let delete = |name: &str| SecretChange::Delete {
        name: name.to_owned(),
    };
    assert_eq!(
        store.change_secret(sales.id, &delete("NOPE"), T0 + 4).await,
        Err(StoreError::NotFound)
    );
    let stored = store.space(sales.id).await.unwrap().unwrap();
    assert_eq!((stored.secrets_revision, stored.revision), (3, 4));
    assert_eq!(stored.updated_at, T0 + 3);
    assert_eq!(
        store
            .change_secret(sales.id, &delete("API_KEY"), T0 + 5)
            .await
            .unwrap(),
        4
    );
    assert_eq!(store.secret(sales.id, "API_KEY").await.unwrap(), None);

    // The other space was never touched, and a space must exist.
    let other = store.space(api.id).await.unwrap().unwrap();
    assert_eq!((other.secrets_revision, other.revision), (0, 1));
    assert_eq!(
        store
            .change_secret(SpaceId::new(), &set("X", b"x"), T0)
            .await,
        Err(StoreError::NotFound)
    );
    // A change that expects the secret to be there, or not, is checked in
    // its own transaction (DB-28 (2)); a refusal changes nothing, not even
    // the revisions.
    let before = store.space(sales.id).await.unwrap().unwrap();
    assert_eq!(
        store
            .change_secret_if(sales.id, &set("DB_URL", b"x"), false, T0 + 3)
            .await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .change_secret_if(sales.id, &set("NEW_ONE", b"x"), true, T0 + 3)
            .await,
        Err(StoreError::Conflict)
    );
    let same = store.space(sales.id).await.unwrap().unwrap();
    assert_eq!(
        (same.secrets_revision, same.revision),
        (before.secrets_revision, before.revision)
    );
    assert!(store.secret(sales.id, "NEW_ONE").await.unwrap().is_none());
    assert_eq!(
        store
            .change_secret_if(sales.id, &set("NEW_ONE", b"x"), false, T0 + 3)
            .await
            .unwrap(),
        before.secrets_revision + 1
    );
    assert_eq!(
        store
            .change_secret_if(
                sales.id,
                &SecretChange::Delete {
                    name: "NEW_ONE".to_owned()
                },
                true,
                T0 + 4
            )
            .await
            .unwrap(),
        before.secrets_revision + 2
    );
}

pub async fn bundles_and_deployments<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = space("sales", &ada);
    let api = space("api-1", &ada);
    store.insert_space(&sales).await.unwrap();
    store.insert_space(&api).await.unwrap();

    let first = bundle(&sales, "sha256:aaaa");
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let second = bundle(&sales, "sha256:bbbb");
    // The same files in another space are another bundle.
    let elsewhere = bundle(&api, "sha256:aaaa");
    for b in [&first, &second, &elsewhere, &first] {
        store.insert_bundle(b).await.unwrap();
    }
    assert_eq!(store.bundle(first.id).await.unwrap(), Some(first.clone()));
    assert_eq!(store.bundle(BundleId::new()).await.unwrap(), None);
    assert_eq!(
        store.bundle_by_hash(sales.id, "sha256:bbbb").await.unwrap(),
        Some(second.clone())
    );
    assert_eq!(
        store.bundle_by_hash(api.id, "sha256:bbbb").await.unwrap(),
        None
    );
    assert_eq!(
        store.list_bundles(sales.id).await.unwrap(),
        [second.clone(), first.clone()]
    );
    assert_eq!(
        store.insert_bundle(&bundle(&sales, "sha256:aaaa")).await,
        Err(StoreError::NameTaken)
    );

    // The first deployment takes the space's lock.
    let one = deployment(&first, &ada);
    store.lock_space(&one).await.unwrap();
    store.lock_space(&one).await.unwrap();
    assert_eq!(store.deployment(one.id).await.unwrap(), Some(one.clone()));
    assert_eq!(store.deployment(DeploymentId::new()).await.unwrap(), None);
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let two = deployment(&second, &ada);
    assert_eq!(store.lock_space(&two).await, Err(StoreError::InProgress));
    assert_eq!(store.deployment(two.id).await.unwrap(), None);
    // The same id with other content is not a repeat.
    let mut other = one.clone();
    other.node_id = "node-2".to_owned();
    assert_eq!(store.lock_space(&other).await, Err(StoreError::Conflict));
    // The same id on another space is not a repeat either, and not a
    // refused key (B2-4 of the review of 5.1-B2).
    let mut moved = one.clone();
    moved.space_id = elsewhere.space_id;
    moved.bundle_id = Some(elsewhere.id);
    assert_eq!(store.lock_space(&moved).await, Err(StoreError::Conflict));
    // Another space has a lock of its own.
    let on_api = deployment(&elsewhere, &ada);
    store.lock_space(&on_api).await.unwrap();
    // A deployment needs a bundle that exists.
    let mut no_bundle = deployment(&elsewhere, &ada);
    no_bundle.bundle_id = Some(BundleId::new());
    no_bundle.space_id = SpaceId::new();
    assert_eq!(store.lock_space(&no_bundle).await, Err(StoreError::InUse));

    assert_eq!(
        store.list_unfinished_deployments().await.unwrap(),
        [one.clone(), on_api.clone()]
    );

    // A state change names the state it leaves.
    let mut planning = one.clone();
    planning.state = DeploymentState::Planning;
    planning.updated_at = T0 + 1;
    assert_eq!(
        store
            .update_deployment(&planning, DeploymentState::Restoring)
            .await,
        Err(StoreError::Conflict)
    );
    let planning = store
        .update_deployment(&planning, DeploymentState::Queued)
        .await
        .unwrap();
    assert_eq!(
        (planning.state, planning.revision, planning.updated_at),
        (DeploymentState::Planning, 2, T0 + 1)
    );
    assert_eq!(
        store.deployment(one.id).await.unwrap(),
        Some(planning.clone())
    );
    // The right state with a stale revision is refused too.
    let mut stale = one.clone();
    stale.state = DeploymentState::Cancelled;
    assert_eq!(
        store
            .update_deployment(&stale, DeploymentState::Planning)
            .await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .update_deployment(&deployment(&first, &ada), DeploymentState::Queued)
            .await,
        Err(StoreError::NotFound)
    );
    // The lock is held through every state that is not an end.
    let mut current = planning;
    for next in [
        DeploymentState::Restoring,
        DeploymentState::Migrating,
        DeploymentState::Starting,
        DeploymentState::Activating,
    ] {
        let leaving = current.state;
        current.state = next;
        current = store.update_deployment(&current, leaving).await.unwrap();
        assert_eq!(store.lock_space(&two).await, Err(StoreError::InProgress));
    }

    // A failure records its code and fault, and gives the lock up.
    let mut failed = current.clone();
    failed.state = DeploymentState::Failed;
    failed.error_code = Some(ErrorCode::DeployInterrupted);
    failed.fault = Some(Fault::Hub);
    failed.finished_at = Some(T0 + 9);
    // What a state change does not write stays as stored.
    failed.node_id = "node-9".to_owned();
    let failed = store
        .update_deployment(&failed, DeploymentState::Activating)
        .await
        .unwrap();
    assert_eq!(failed.node_id, "node-1");
    assert_eq!(
        (failed.error_code, failed.fault, failed.finished_at),
        (
            Some(ErrorCode::DeployInterrupted),
            Some(Fault::Hub),
            Some(T0 + 9)
        )
    );
    assert_eq!(
        store.deployment(one.id).await.unwrap(),
        Some(failed.clone())
    );
    assert_eq!(
        store.list_unfinished_deployments().await.unwrap(),
        vec![on_api.clone()]
    );
    store.lock_space(&two).await.unwrap();

    // A success names its version; a cancelled one frees the lock as well.
    let made = store.insert_version(&version(&second)).await.unwrap();
    let mut succeeded = two.clone();
    succeeded.state = DeploymentState::Succeeded;
    succeeded.version_id = Some(made.id);
    succeeded.finished_at = Some(T0 + 20);
    let succeeded = store
        .update_deployment(&succeeded, DeploymentState::Queued)
        .await
        .unwrap();
    assert_eq!(succeeded.version_id, Some(made.id));
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let three = deployment(&second, &ada);
    store.lock_space(&three).await.unwrap();
    let mut cancelled = three.clone();
    cancelled.state = DeploymentState::Cancelled;
    let cancelled = store
        .update_deployment(&cancelled, DeploymentState::Queued)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let four = deployment(&second, &ada);
    store.lock_space(&four).await.unwrap();

    // Lists are newest first and paged.
    assert_eq!(
        store.list_deployments(sales.id, None, 10).await.unwrap(),
        [
            four.clone(),
            cancelled.clone(),
            succeeded.clone(),
            failed.clone()
        ]
    );
    assert_eq!(
        store
            .list_deployments(sales.id, Some(cancelled.id), 1)
            .await
            .unwrap(),
        vec![succeeded.clone()]
    );
    assert_eq!(
        store.list_deployments(api.id, None, 10).await.unwrap(),
        vec![on_api.clone()]
    );

    // A bundle in use is kept.
    assert_eq!(store.delete_bundle(first.id).await, Err(StoreError::InUse));
    let unused = bundle(&sales, "sha256:cccc");
    store.insert_bundle(&unused).await.unwrap();
    store.delete_bundle(unused.id).await.unwrap();
    store.delete_bundle(unused.id).await.unwrap();
    assert_eq!(store.bundle(unused.id).await.unwrap(), None);
}

pub async fn changes<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = space("sales", &ada);
    let api = space("api-1", &ada);
    store.insert_space(&sales).await.unwrap();
    store.insert_space(&api).await.unwrap();

    let mut all = Vec::new();
    for kind in [
        ChangeKind::Settings,
        ChangeKind::Secrets,
        ChangeKind::Rollback,
        ChangeKind::Restart,
    ] {
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let c = change(&sales, &ada, kind);
        store.insert_change(&c).await.unwrap();
        store.insert_change(&c).await.unwrap();
        all.push(c);
    }
    let on_api = change(&api, &ada, ChangeKind::Restart);
    store.insert_change(&on_api).await.unwrap();
    assert_eq!(store.change(all[2].id).await.unwrap(), Some(all[2].clone()));
    assert_eq!(store.change(ChangeId::new()).await.unwrap(), None);
    let mut differs = all[0].clone();
    differs.kind = ChangeKind::Restart;
    assert_eq!(
        store.insert_change(&differs).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .insert_change(&change(&sales, &user("ghost"), ChangeKind::Restart))
            .await,
        Err(StoreError::InUse)
    );

    let newest_first: Vec<_> = all.iter().rev().cloned().collect();
    assert_eq!(
        store.list_changes(sales.id, None, 10).await.unwrap(),
        newest_first
    );
    assert_eq!(
        store
            .list_changes(sales.id, Some(all[2].id), 1)
            .await
            .unwrap(),
        [all[1].clone()]
    );

    let mut applying = all[0].clone();
    applying.state = ChangeState::Applying;
    applying.updated_at = T0 + 1;
    assert_eq!(
        store.update_change(&applying, ChangeState::Applying).await,
        Err(StoreError::Conflict)
    );
    let applying = store
        .update_change(&applying, ChangeState::Pending)
        .await
        .unwrap();
    assert_eq!(
        (applying.state, applying.revision),
        (ChangeState::Applying, 2)
    );
    let mut failed = applying.clone();
    failed.state = ChangeState::Failed;
    failed.error_code = Some(ErrorCode::InstanceReadinessTimeout);
    failed.finished_at = Some(T0 + 7);
    let failed = store
        .update_change(&failed, ChangeState::Applying)
        .await
        .unwrap();
    assert_eq!(store.change(all[0].id).await.unwrap(), Some(failed.clone()));
    assert_eq!(failed.error_code, Some(ErrorCode::InstanceReadinessTimeout));
    assert_eq!(
        store.update_change(&applying, ChangeState::Applying).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .update_change(
                &change(&sales, &ada, ChangeKind::Restart),
                ChangeState::Pending
            )
            .await,
        Err(StoreError::NotFound)
    );

    let mut done = all[1].clone();
    done.state = ChangeState::Succeeded;
    // What a change says besides an error is kept with its row (DB-31 (4)).
    done.note = Some("the owner's approval was not recorded".to_owned());
    let done = store
        .update_change(&done, ChangeState::Pending)
        .await
        .unwrap();
    assert_eq!(
        done.note.as_deref(),
        Some("the owner's approval was not recorded")
    );
    assert_eq!(store.change(done.id).await.unwrap(), Some(done.clone()));
    assert_eq!(store.change(all[0].id).await.unwrap().unwrap().note, None);
    let mut unfinished = vec![all[2].clone(), all[3].clone(), on_api.clone()];
    unfinished.sort_by_key(|c| c.id);
    assert_eq!(store.list_unfinished_changes().await.unwrap(), unfinished);
}

/// The environment of each space's active version, by the name of the tree
/// it runs from: the key, the claim's tree once there is one, the proved
/// tree before a newer one; a space without a version is not among them.
pub async fn served_trees<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    assert_eq!(store.list_served_trees().await.unwrap(), []);
    let (shared, own) = (environment("0123"), environment("4567"));
    store.insert_environment(&shared).await.unwrap();
    store.insert_environment(&own).await.unwrap();
    for (name, environments) in [
        ("c-own", vec![&shared, &own]),
        ("a-shared", vec![&shared]),
        ("b-shared", vec![&shared]),
        ("d-empty", vec![]),
    ] {
        let mut space = space(name, &ada);
        store.insert_space(&space).await.unwrap();
        let files = bundle(&space, "sha256:aaaa");
        store.insert_bundle(&files).await.unwrap();
        for environment in environments {
            let mut made = version(&files);
            made.environment_id = Some(environment.id);
            let made = store.insert_version(&made).await.unwrap();
            space.active_version_id = Some(made.id);
        }
        store.update_space(&space).await.unwrap();
    }
    let served = async || -> Vec<(String, String)> {
        let rows = store.list_served_trees().await.unwrap();
        rows.into_iter()
            .map(|row| (row.space.to_string(), row.tree))
            .collect()
    };
    let trees = |shared: &str| {
        [
            ("a-shared", shared),
            ("b-shared", shared),
            ("c-own", "4567"),
        ]
        .map(|(space, tree)| (space.to_owned(), tree.to_owned()))
        .to_vec()
    };
    assert_eq!(served().await, trees("0123"));
    let node = crate::model::NodeId::new();
    for number in [1, 2] {
        store.claim_environment(shared.id, &node, T0).await.unwrap();
        let tree = format!("0123.{number}");
        store
            .finish_environment_claim(
                shared.id,
                &crate::model::ClaimEnd {
                    number,
                    member: &node,
                    tree: &tree,
                    replaced: None,
                    size: None,
                },
                T0,
            )
            .await
            .unwrap();
        let claim = store.environment_claim(shared.id).await.unwrap().unwrap();
        assert_eq!(served().await, trees(&claim.served_name("0123")));
    }
}

/// The spaces that serve an uploaded program are named by the version that
/// is active, and only for a program that a Hub checked; and the deployment
/// that made a version is found by the version.
pub async fn serving_uploaded<S: Store>(store: &S) {
    let ada = user("ada");
    let ben = user("ben");
    store.insert_user(&ada).await.unwrap();
    store.insert_user(&ben).await.unwrap();
    assert_eq!(store.list_serving_uploaded().await.unwrap(), []);
    let plan = |environment: serde_json::Value| {
        let mut plan = serde_json::to_value(VersionPlan::placeholder()).unwrap();
        plan["environment"] = environment;
        serde_json::from_value::<VersionPlan>(plan).unwrap()
    };
    let python = VersionPlan::placeholder();
    let unchecked = plan(serde_json::json!({"kind": "prebuilt_binary", "path": "a"}));
    let uploaded = plan(serde_json::json!({"kind": "prebuilt_binary", "path": "a",
        "checked": {"sha256": "ab", "size": 1, "arch": "x86_64", "linking": "static"}}));
    // Its text holds the word and its environment is another.
    let mut named_so = python.clone();
    let VersionPlan::Service(service) = &mut named_so else {
        panic!("a service")
    };
    service.launch.command = vec!["prebuilt_binary".to_owned()];
    let mut served = Vec::new();
    let team = super::galaxy("team");
    let first = super::galaxy_member(&team, crate::model::Principal::User(ada.id), "owner");
    store.insert_galaxy(&team, &first, 9).await.unwrap();
    for (name, plans) in [
        ("b-serves", vec![&python, &uploaded]),
        // A galaxy's space is listed as an account's is.
        ("a-serves", vec![&uploaded]),
        ("c-served", vec![&uploaded, &python]),
        ("d-unchecked", vec![&unchecked]),
        ("e-named-so", vec![&named_so]),
        ("f-empty", vec![]),
    ] {
        let mut space = space(name, &ada);
        if name == "a-serves" {
            space.owner = Owner::Galaxy(team.id);
            store.insert_space_in_galaxy(&space, ada.id).await.unwrap();
        } else {
            store.insert_space(&space).await.unwrap();
        }
        let files = bundle(&space, "sha256:aaaa");
        store.insert_bundle(&files).await.unwrap();
        for plan in plans {
            let mut made = version(&files);
            made.plan = plan.clone();
            let made = store.insert_version(&made).await.unwrap();
            space.active_version_id = Some(made.id);
            if name.ends_with("-serves") && *plan == uploaded {
                served.push((space.clone(), files.clone(), made));
            }
        }
        store.update_space(&space).await.unwrap();
    }
    served.reverse();
    let wanted: Vec<_> = served
        .iter()
        .map(|(space, _, made)| crate::model::ServesUploaded {
            space_id: space.id,
            space: space.name.clone(),
            version_id: made.id,
            number: made.number,
            created_at: made.created_at,
            plan: uploaded.clone(),
        })
        .collect();
    assert_eq!(store.list_serving_uploaded().await.unwrap(), wanted);
    assert_eq!((wanted[0].number, wanted[1].number), (1, 2));

    // The first deployment that names the version made it, whichever was
    // stored first.
    let (_, files, made) = &served[0];
    assert_eq!(store.deployment_of_version(made.id).await.unwrap(), None);
    let mut rows = Vec::new();
    for (by, at) in [(&ben, T0 + 5), (&ada, T0 + 2)] {
        let mut row = deployment(files, by);
        row.created_at = at;
        row.state = DeploymentState::Succeeded;
        row.version_id = Some(made.id);
        store.lock_space(&row).await.unwrap();
        rows.push(row);
    }
    let found = store.deployment_of_version(made.id).await.unwrap();
    assert_eq!(
        found.map(|row| (row.id, row.user_id)),
        Some((rows[1].id, ada.id))
    );
    let other = served[1].2.id;
    assert_eq!(store.deployment_of_version(other).await.unwrap(), None);
}

pub async fn versions<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let mut sales = space("sales", &ada);
    let api = space("api-1", &ada);
    store.insert_space(&sales).await.unwrap();
    store.insert_space(&api).await.unwrap();
    let files = bundle(&sales, "sha256:aaaa");
    let api_files = bundle(&api, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    store.insert_bundle(&api_files).await.unwrap();
    let env = environment("key-1");
    store.insert_environment(&env).await.unwrap();

    // Numbers start at 1 in each space; the number given is not used.
    let mut wanted = version(&files);
    wanted.number = 77;
    wanted.environment_id = Some(env.id);
    wanted.settings.capacity.max_instances = Some(3);
    wanted.params = serde_json::from_value(serde_json::json!({
        "region": {"type": "string", "default": "north", "choices": ["north", "south"]},
        "day": {"type": "date", "default": "2026-01-31"},
    }))
    .unwrap();
    let one = store.insert_version(&wanted).await.unwrap();
    assert_eq!(one.number, 1);
    assert_eq!(store.version(one.id).await.unwrap(), Some(one.clone()));
    assert_eq!(one.plan.service(), Some(&super::plan()));
    assert_eq!(one.settings.capacity.max_instances, Some(3));
    // The declarations of parameters are kept as given (stage 3d).
    assert_eq!(one.params, wanted.params);
    assert_eq!(one.params.len(), 2);
    // A repeat stores nothing and returns the first number.
    assert_eq!(store.insert_version(&wanted).await.unwrap(), one);
    let two = store.insert_version(&version(&files)).await.unwrap();
    let three = store.insert_version(&version(&files)).await.unwrap();
    assert_eq!((two.number, three.number), (2, 3));
    let api_one = store.insert_version(&version(&api_files)).await.unwrap();
    assert_eq!(api_one.number, 1);
    let mut differs = wanted.clone();
    differs.definition_version = "2.0.0".to_owned();
    assert_eq!(
        store.insert_version(&differs).await,
        Err(StoreError::Conflict)
    );
    let mut no_bundle = version(&files);
    no_bundle.bundle_id = BundleId::new();
    assert_eq!(
        store.insert_version(&no_bundle).await,
        Err(StoreError::InUse)
    );

    assert_eq!(store.version(VersionId::new()).await.unwrap(), None);
    assert_eq!(
        store.version_by_number(sales.id, 2).await.unwrap(),
        Some(two.clone())
    );
    assert_eq!(store.version_by_number(sales.id, 9).await.unwrap(), None);
    assert_eq!(store.version_by_number(api.id, 2).await.unwrap(), None);
    assert_eq!(
        store.list_versions(sales.id).await.unwrap(),
        [three.clone(), two.clone(), one.clone()]
    );

    // Activating a version is an update of the space.
    sales.active_version_id = Some(three.id);
    let sales = store.update_space(&sales).await.unwrap();
    assert_eq!(sales.active_version_id, Some(three.id));

    // The active version cannot be deleted; an old one can, and the
    // deployment that made it stays, without it.
    assert_eq!(
        store.delete_version(three.id, T0 + 1).await,
        Err(StoreError::InUse)
    );
    let mut made_one = deployment(&files, &ada);
    made_one.state = DeploymentState::Succeeded;
    made_one.version_id = Some(one.id);
    store.lock_space(&made_one).await.unwrap();
    store.delete_version(one.id, T0 + 1).await.unwrap();
    store.delete_version(one.id, T0 + 1).await.unwrap();
    assert_eq!(store.version(one.id).await.unwrap(), None);
    let kept = store.deployment(made_one.id).await.unwrap().unwrap();
    assert_eq!(
        (kept.version_id, kept.revision, kept.updated_at),
        (None, 2, T0 + 1)
    );
    assert_eq!(
        store.list_versions(sales.id).await.unwrap(),
        [three.clone(), two.clone()]
    );
    // A number is not given twice while a higher one is stored.
    let four = store.insert_version(&version(&files)).await.unwrap();
    assert_eq!(four.number, 4);
    // A bundle with versions is kept.
    assert_eq!(store.delete_bundle(files.id).await, Err(StoreError::InUse));
}

pub async fn environments<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    let files = bundle(&sales, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();

    let shared = environment("key-shared");
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let mut private = environment("key-private");
    private.kind = EnvironmentKind::RRenv;
    private.private_space_id = Some(sales.id);
    private.last_used_at = T0 + 500;
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let mut idle = environment("key-idle");
    idle.last_used_at = T0 - 500;
    for e in [&shared, &private, &idle, &shared] {
        store.insert_environment(e).await.unwrap();
    }
    assert_eq!(
        store.environment(private.id).await.unwrap(),
        Some(private.clone())
    );
    assert_eq!(
        store.environment_by_key("key-shared").await.unwrap(),
        Some(shared.clone())
    );
    assert_eq!(store.environment_by_key("key-none").await.unwrap(), None);
    assert_eq!(store.environment(EnvironmentId::new()).await.unwrap(), None);
    assert_eq!(
        store.insert_environment(&environment("key-shared")).await,
        Err(StoreError::NameTaken)
    );
    let mut orphan = environment("key-orphan");
    orphan.private_space_id = Some(SpaceId::new());
    assert_eq!(
        store.insert_environment(&orphan).await,
        Err(StoreError::InUse)
    );

    // A change of state compares revisions.
    let ready = store
        .set_environment_state(
            shared.id,
            1,
            EnvironmentState::Ready,
            Some(123_456_789_012),
            T0 + 3,
        )
        .await
        .unwrap();
    assert_eq!(
        (ready.state, ready.size, ready.revision, ready.updated_at),
        (EnvironmentState::Ready, Some(123_456_789_012), 2, T0 + 3)
    );
    assert_eq!(
        store.environment(shared.id).await.unwrap(),
        Some(ready.clone())
    );
    assert_eq!(
        store
            .set_environment_state(shared.id, 1, EnvironmentState::Failed, None, T0 + 4)
            .await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .set_environment_state(EnvironmentId::new(), 1, EnvironmentState::Failed, None, T0)
            .await,
        Err(StoreError::NotFound)
    );
    assert_eq!(
        store
            .list_environments_in_state(EnvironmentState::Building)
            .await
            .unwrap(),
        [private.clone(), idle.clone()]
    );
    assert_eq!(
        store
            .list_environments_in_state(EnvironmentState::Ready)
            .await
            .unwrap(),
        vec![ready.clone()]
    );
    assert_eq!(
        store
            .list_environments_in_state(EnvironmentState::Deleting)
            .await
            .unwrap(),
        []
    );

    // A use is recorded, never moves back, and does not disturb a change
    // of state made with the revision read before it.
    store.touch_environment(shared.id, T0 + 900).await.unwrap();
    store.touch_environment(shared.id, T0 + 100).await.unwrap();
    store
        .touch_environment(EnvironmentId::new(), T0)
        .await
        .unwrap();
    let touched = store.environment(shared.id).await.unwrap().unwrap();
    assert_eq!((touched.last_used_at, touched.revision), (T0 + 900, 2));
    let deleting = store
        .set_environment_state(shared.id, 2, EnvironmentState::Deleting, ready.size, T0 + 5)
        .await
        .unwrap();
    assert_eq!(deleting.last_used_at, T0 + 900);

    // Retention: unused since a time, and no version refers to it.
    let mut uses_idle = version(&files);
    uses_idle.environment_id = Some(idle.id);
    let uses_idle = store.insert_version(&uses_idle).await.unwrap();
    assert_eq!(
        store
            .list_environments_unused_since(T0 + 501)
            .await
            .unwrap(),
        vec![private.clone()]
    );
    assert_eq!(
        store
            .list_environments_unused_since(T0 + 500)
            .await
            .unwrap(),
        []
    );
    assert_eq!(
        store.delete_environment(idle.id, 1).await,
        Err(StoreError::InUse)
    );
    store.delete_version(uses_idle.id, T0).await.unwrap();
    assert_eq!(
        store
            .list_environments_unused_since(T0 + 501)
            .await
            .unwrap(),
        [idle.clone(), private.clone()]
    );

    // Deleting needs the current revision, and is safe to repeat.
    assert_eq!(
        store.delete_environment(shared.id, 1).await,
        Err(StoreError::Conflict)
    );
    store.delete_environment(shared.id, 3).await.unwrap();
    store.delete_environment(shared.id, 3).await.unwrap();
    assert_eq!(store.environment_by_key("key-shared").await.unwrap(), None);
    store.delete_environment(idle.id, 1).await.unwrap();
}

pub async fn deleting_a_space_with_all_it_owns<S: Store>(store: &S) {
    let ada = user("ada");
    let bob = user("bob");
    store.insert_user(&ada).await.unwrap();
    store.insert_user(&bob).await.unwrap();
    let sales = space("sales", &ada);
    let api = space("api-1", &ada);
    store.insert_space(&sales).await.unwrap();
    store.insert_space(&api).await.unwrap();

    // Give both spaces one of everything.
    let shared_env = environment("key-shared");
    store.insert_environment(&shared_env).await.unwrap();
    let signed_in = session(&bob, "s-bob");
    store.insert_session(&signed_in).await.unwrap();
    let mut kept = Vec::new();
    for sp in [&sales, &api] {
        let n = sp.name.as_str();
        store
            .put_access_rule(&AccessRule {
                created_at: T0,
                space_id: sp.id,
                principal: Principal::User(bob.id),
                role: SpaceRole::Viewer,
                galaxy_bound: false,
            })
            .await
            .unwrap();
        let secret = SecretChange::Set {
            name: "KEY".to_owned(),
            key_id: "key-1".to_owned(),
            ciphertext: vec![1, 2, 3],
        };
        store.change_secret(sp.id, &secret, T0).await.unwrap();
        store
            .insert_content_session(
                &content_session(store, &signed_in, sp, &format!("c-{n}")).await,
            )
            .await
            .unwrap();
        store
            .insert_auth_code(&auth_code(&signed_in, sp, &format!("code-{n}")))
            .await
            .unwrap();
        let files = bundle(sp, "sha256:aaaa");
        store.insert_bundle(&files).await.unwrap();
        let mut private_env = environment(&format!("key-private-{n}"));
        private_env.private_space_id = Some(sp.id);
        store.insert_environment(&private_env).await.unwrap();
        let mut with_private = version(&files);
        with_private.environment_id = Some(private_env.id);
        let with_private = store.insert_version(&with_private).await.unwrap();
        let mut with_shared = version(&files);
        with_shared.environment_id = Some(shared_env.id);
        let with_shared = store.insert_version(&with_shared).await.unwrap();
        let mut done = deployment(&files, &ada);
        done.state = DeploymentState::Succeeded;
        done.version_id = Some(with_private.id);
        store.lock_space(&done).await.unwrap();
        let running = deployment(&files, &ada);
        store.lock_space(&running).await.unwrap();
        let restart = change(sp, &ada, ChangeKind::Restart);
        store.insert_change(&restart).await.unwrap();
        store
            .insert_events(&[Event::new("space.created", T0).space(sp.id)])
            .await
            .unwrap();
        let mut current = store.space(sp.id).await.unwrap().unwrap();
        current.active_version_id = Some(with_shared.id);
        let current = store.update_space(&current).await.unwrap();
        kept.push((current, files, private_env, with_private, running, restart));
    }
    let (sales_now, files, private_env, a_version, running, restart) = kept.remove(0);
    let (api_now, api_files, api_env, api_version, api_running, api_restart) = kept.remove(0);

    // The plain delete refuses a space that still owns rows.
    assert_eq!(
        store.delete_space(sales.id, sales_now.revision).await,
        Err(StoreError::InUse)
    );
    // The cascade needs the current revision, and changes nothing without.
    assert_eq!(
        store.delete_space_cascade(sales.id, 1).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(store.list_secrets(sales.id).await.unwrap().len(), 1);

    store
        .delete_space_cascade(sales.id, sales_now.revision)
        .await
        .unwrap();
    store
        .delete_space_cascade(sales.id, sales_now.revision)
        .await
        .unwrap();
    assert_eq!(store.space(sales.id).await.unwrap(), None);
    assert_eq!(store.list_access_rules(sales.id).await.unwrap(), []);
    assert_eq!(store.list_secrets(sales.id).await.unwrap(), []);
    assert_eq!(
        store.content_session_by_hash("c-sales").await.unwrap(),
        None
    );
    assert_eq!(store.auth_code_by_hash("code-sales").await.unwrap(), None);
    assert_eq!(
        store.list_deployments(sales.id, None, 10).await.unwrap(),
        []
    );
    assert_eq!(store.deployment(running.id).await.unwrap(), None);
    assert_eq!(store.change(restart.id).await.unwrap(), None);
    assert_eq!(store.list_versions(sales.id).await.unwrap(), []);
    assert_eq!(store.version(a_version.id).await.unwrap(), None);
    assert_eq!(store.bundle(files.id).await.unwrap(), None);
    assert_eq!(store.environment(private_env.id).await.unwrap(), None);

    // Events are kept, and so is everything that is not the space's.
    assert_eq!(
        store
            .list_events(Some(sales.id), None, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(store.environment(shared_env.id).await.unwrap().is_some());
    assert!(store.session(signed_in.id).await.unwrap().is_some());
    assert!(store.user(ada.id).await.unwrap().is_some());
    assert_eq!(store.space(api.id).await.unwrap(), Some(api_now.clone()));
    assert_eq!(store.list_access_rules(api.id).await.unwrap().len(), 1);
    assert_eq!(store.list_secrets(api.id).await.unwrap().len(), 1);
    assert!(
        store
            .content_session_by_hash("c-api-1")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .auth_code_by_hash("code-api-1")
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        store
            .list_deployments(api.id, None, 10)
            .await
            .unwrap()
            .len(),
        2
    );
    assert!(store.deployment(api_running.id).await.unwrap().is_some());
    assert!(store.change(api_restart.id).await.unwrap().is_some());
    assert_eq!(store.list_versions(api.id).await.unwrap().len(), 2);
    assert!(store.version(api_version.id).await.unwrap().is_some());
    assert!(store.bundle(api_files.id).await.unwrap().is_some());
    assert!(store.environment(api_env.id).await.unwrap().is_some());
    assert_eq!(
        store.list_unfinished_deployments().await.unwrap(),
        [api_running]
    );

    // The name is free again.
    store.insert_space(&space("sales", &ada)).await.unwrap();
}

pub async fn deleting_a_user<S: Store>(store: &S) {
    let ada = user("ada");
    let bob = user("bob");
    store.insert_user(&ada).await.unwrap();
    store.insert_user(&bob).await.unwrap();
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    let staff = group("staff");
    store.insert_group(&staff).await.unwrap();

    // Bob has a token, a session with a content session and a code, a
    // membership, an identity and a rule.
    store.insert_token(&token(&bob, "hash-bob")).await.unwrap();
    let signed_in = session(&bob, "s-bob");
    store.insert_session(&signed_in).await.unwrap();
    store
        .insert_content_session(&content_session(store, &signed_in, &sales, "c-bob").await)
        .await
        .unwrap();
    store
        .insert_auth_code(&auth_code(&signed_in, &sales, "code-bob"))
        .await
        .unwrap();
    store.add_group_member(staff.id, bob.id, T0).await.unwrap();
    store.add_group_member(staff.id, ada.id, T0).await.unwrap();
    store
        .insert_identity(&Identity {
            id: IdentityId::new(),
            created_at: T0,
            user_id: bob.id,
            provider: "oidc".to_owned(),
            subject: "bob".to_owned(),
        })
        .await
        .unwrap();
    for who in [&ada, &bob] {
        store
            .put_access_rule(&AccessRule {
                created_at: T0,
                space_id: sales.id,
                principal: Principal::User(who.id),
                role: SpaceRole::Collaborator,
                galaxy_bound: false,
            })
            .await
            .unwrap();
    }
    store.insert_token(&token(&ada, "hash-ada")).await.unwrap();

    // An account that owns a space, or made a deployment, is kept whole.
    assert_eq!(store.delete_user(ada.id, 1).await, Err(StoreError::InUse));
    assert!(store.token_by_hash("hash-ada").await.unwrap().is_some());
    assert_eq!(store.list_groups_of_user(ada.id).await.unwrap().len(), 1);
    let files = bundle(&sales, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let by_bob = deployment(&files, &bob);
    store.lock_space(&by_bob).await.unwrap();
    assert_eq!(store.delete_user(bob.id, 1).await, Err(StoreError::InUse));
    assert!(store.token_by_hash("hash-bob").await.unwrap().is_some());
    assert!(store.session(signed_in.id).await.unwrap().is_some());
    assert!(store.auth_code_by_hash("code-bob").await.unwrap().is_some());

    // Once nothing of that kind refers to it, it goes with what is its own.
    let sales_now = store.space(sales.id).await.unwrap().unwrap();
    store
        .delete_space_cascade(sales.id, sales_now.revision)
        .await
        .unwrap();
    let again = space("sales", &ada);
    store.insert_space(&again).await.unwrap();
    store
        .put_access_rule(&AccessRule {
            created_at: T0,
            space_id: again.id,
            principal: Principal::User(bob.id),
            role: SpaceRole::Viewer,
            galaxy_bound: false,
        })
        .await
        .unwrap();
    assert_eq!(
        store.delete_user(bob.id, 7).await,
        Err(StoreError::Conflict)
    );
    store.delete_user(bob.id, 1).await.unwrap();
    store.delete_user(bob.id, 1).await.unwrap();
    assert_eq!(store.user(bob.id).await.unwrap(), None);
    assert_eq!(store.token_by_hash("hash-bob").await.unwrap(), None);
    assert_eq!(store.session(signed_in.id).await.unwrap(), None);
    assert_eq!(
        store.identity_by_subject("oidc", "bob").await.unwrap(),
        None
    );
    assert_eq!(store.list_access_rules(again.id).await.unwrap(), []);
    assert_eq!(
        store.list_group_members(staff.id).await.unwrap(),
        vec![ada.clone()]
    );
    assert!(store.token_by_hash("hash-ada").await.unwrap().is_some());
    // The name is free again.
    store.insert_user(&user("bob")).await.unwrap();
}

pub async fn addresses<S: Store>(store: &S) {
    use openseat_types::api::addresses::AddressKind;

    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    let sales = space("sales", &owner);
    let api = space("api-docs", &owner);
    store.insert_space(&sales).await.unwrap();
    store.insert_space(&api).await.unwrap();
    // Inserting a space again changes nothing, and adds no second address.
    store.insert_space(&sales).await.unwrap();

    // A space has the address made from its name, and it is primary.
    let generated = generated_address(store, &sales).await;
    assert_eq!(generated.value, sales.name.as_str());
    assert_eq!(generated.kind, AddressKind::Generated);
    assert!(generated.is_primary);
    assert_eq!(generated.created_at, sales.created_at);
    assert_eq!(
        store.addresses_of_space(sales.id).await.unwrap(),
        std::slice::from_ref(&generated)
    );
    assert_eq!(
        store.address(generated.id).await.unwrap(),
        Some(generated.clone())
    );
    assert_eq!(
        store.address_by_value("sales").await.unwrap(),
        Some(generated.clone())
    );
    assert_eq!(store.address_by_value("nothing").await.unwrap(), None);

    // Aliases: listed after the generated address, by value.
    let shop = alias(&sales, "shop");
    let cart = alias(&sales, "cart");
    assert_eq!(
        store.insert_address(&shop, 2).await.unwrap(),
        AddressAdded::Added
    );
    assert_eq!(
        store.insert_address(&cart, 2).await.unwrap(),
        AddressAdded::Added
    );
    // Repeating an insert is safe, and does not count twice.
    assert_eq!(
        store.insert_address(&shop, 2).await.unwrap(),
        AddressAdded::Added
    );
    let values = |list: Vec<crate::model::Address>| -> Vec<String> {
        list.iter().map(|a| a.value.to_string()).collect()
    };
    assert_eq!(
        values(store.addresses_of_space(sales.id).await.unwrap()),
        ["sales", "cart", "shop"]
    );
    assert_eq!(
        store.address_by_value("shop").await.unwrap(),
        Some(shop.clone())
    );

    // The limit counts aliases, not the generated address.
    assert_eq!(
        store
            .insert_address(&alias(&sales, "third"), 2)
            .await
            .unwrap(),
        AddressAdded::LimitReached
    );
    assert_eq!(store.address_by_value("third").await.unwrap(), None);
    assert_eq!(
        store.insert_address(&alias(&api, "none"), 0).await.unwrap(),
        AddressAdded::LimitReached
    );

    // A value is the address of one space: not the name of another space,
    // not an alias of another space, not an address of the same space.
    for taken in ["api-docs", "shop", "sales"] {
        for of in [&sales, &api] {
            assert_eq!(
                store.insert_address(&alias(of, taken), 100).await,
                Err(StoreError::NameTaken),
                "{taken}"
            );
        }
    }
    // Nor can a new space take a name that is an alias. Nothing of it is
    // stored.
    let late = space("shop", &owner);
    assert_eq!(store.insert_space(&late).await, Err(StoreError::NameTaken));
    assert_eq!(store.space(late.id).await.unwrap(), None);
    assert_eq!(store.addresses_of_space(late.id).await.unwrap(), []);

    // An alias of a space that does not exist, and an address that is not
    // a plain alias, are refused.
    let nowhere = space("nowhere", &owner);
    assert_eq!(
        store.insert_address(&alias(&nowhere, "lost"), 5).await,
        Err(StoreError::NotFound)
    );
    let mut primary = alias(&api, "first");
    primary.is_primary = true;
    assert_eq!(
        store.insert_address(&primary, 5).await,
        Err(StoreError::Conflict)
    );
    let mut second_generated = alias(&api, "second");
    second_generated.kind = AddressKind::Generated;
    assert_eq!(
        store.insert_address(&second_generated, 5).await,
        Err(StoreError::Conflict)
    );

    // A custom domain is counted apart from the aliases, against its own
    // limit, and its value is unique with every other address.
    let shop_domain = domain(&sales, "shop.example.org");
    assert_eq!(
        store.insert_address(&shop_domain, 1).await.unwrap(),
        AddressAdded::Added
    );
    assert_eq!(
        store
            .insert_address(&domain(&sales, "cart.example.org"), 1)
            .await
            .unwrap(),
        AddressAdded::LimitReached
    );
    assert_eq!(
        store
            .insert_address(&domain(&api, "shop.example.org"), 5)
            .await,
        Err(StoreError::NameTaken)
    );
    assert_eq!(
        store
            .address_by_value("shop.example.org")
            .await
            .unwrap()
            .map(|a| a.kind),
        Some(AddressKind::Domain)
    );
    let mut primary_domain = domain(&api, "api.example.org");
    primary_domain.is_primary = true;
    assert_eq!(
        store.insert_address(&primary_domain, 5).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .delete_address(sales.id, "shop.example.org", T0)
            .await
            .unwrap(),
        Some(shop_domain)
    );

    // The primary address: one at a time, and it can go back.
    let now_primary = store
        .set_primary_address(sales.id, "shop", T0 + 5)
        .await
        .unwrap()
        .unwrap();
    assert!(now_primary.is_primary);
    assert_eq!((now_primary.id, now_primary.revision), (shop.id, 2));
    assert_eq!(
        store.address(shop.id).await.unwrap(),
        Some(now_primary.clone())
    );
    let primaries = |list: Vec<crate::model::Address>| -> Vec<String> {
        list.iter()
            .filter(|a| a.is_primary)
            .map(|a| a.value.to_string())
            .collect()
    };
    assert_eq!(
        primaries(store.addresses_of_space(sales.id).await.unwrap()),
        ["shop"]
    );
    // Setting it again changes nothing.
    assert_eq!(
        store
            .set_primary_address(sales.id, "shop", T0 + 6)
            .await
            .unwrap(),
        Some(now_primary)
    );
    // An address of another space, or none, cannot be this space's primary.
    for other in ["api-docs", "nothing"] {
        assert_eq!(
            store
                .set_primary_address(sales.id, other, T0 + 7)
                .await
                .unwrap(),
            None
        );
    }
    store
        .set_primary_address(sales.id, "sales", T0 + 8)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        primaries(store.addresses_of_space(sales.id).await.unwrap()),
        ["sales"]
    );

    // Removing: only an alias, only of this space. Removing the primary
    // alias makes the generated address primary again.
    assert_eq!(
        store
            .delete_address(sales.id, "sales", T0 + 9)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store.delete_address(api.id, "shop", T0 + 9).await.unwrap(),
        None
    );
    assert_eq!(
        store
            .delete_address(sales.id, "nothing", T0 + 9)
            .await
            .unwrap(),
        None
    );
    assert_eq!(store.addresses_of_space(sales.id).await.unwrap().len(), 3);
    store
        .set_primary_address(sales.id, "cart", T0 + 10)
        .await
        .unwrap()
        .unwrap();
    let removed = store
        .delete_address(sales.id, "cart", T0 + 11)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(removed.id, cart.id);
    assert_eq!(store.address_by_value("cart").await.unwrap(), None);
    assert_eq!(
        primaries(store.addresses_of_space(sales.id).await.unwrap()),
        ["sales"]
    );
    // The value is free again, for any space.
    assert_eq!(
        store.insert_address(&alias(&api, "cart"), 5).await.unwrap(),
        AddressAdded::Added
    );

    // Deleting a space frees its name and its aliases.
    let api_stored = store.space(api.id).await.unwrap().unwrap();
    store
        .delete_space(api.id, api_stored.revision)
        .await
        .unwrap();
    assert_eq!(store.addresses_of_space(api.id).await.unwrap(), []);
    for free in ["cart", "api-docs"] {
        assert_eq!(store.address_by_value(free).await.unwrap(), None);
    }
    let sales_stored = store.space(sales.id).await.unwrap().unwrap();
    store
        .delete_space_cascade(sales.id, sales_stored.revision)
        .await
        .unwrap();
    assert_eq!(store.address_by_value("shop").await.unwrap(), None);
    assert_eq!(store.address_by_value("sales").await.unwrap(), None);
    store.insert_space(&space("shop", &owner)).await.unwrap();
}

pub async fn content_sessions_of_addresses<S: Store>(store: &S) {
    use crate::model::SessionAddress;

    let owner = user("owner");
    store.insert_user(&owner).await.unwrap();
    let sales = space("sales", &owner);
    store.insert_space(&sales).await.unwrap();
    let shop = alias(&sales, "shop");
    store.insert_address(&shop, 5).await.unwrap();
    let signed_in = session(&owner, "s-1");
    store.insert_session(&signed_in).await.unwrap();

    // A session at the generated address, one at the alias, and one of the
    // whole content host.
    let at_name = content_session(store, &signed_in, &sales, "c-name").await;
    let mut at_alias = content_session(store, &signed_in, &sales, "c-alias").await;
    at_alias.at = Some(SessionAddress {
        space_id: sales.id,
        address_id: shop.id,
    });
    let mut host_wide = content_session(store, &signed_in, &sales, "c-host").await;
    host_wide.at = None;
    for c in [&at_name, &at_alias, &host_wide] {
        store.insert_content_session(c).await.unwrap();
        assert_eq!(
            store
                .content_session_by_hash(&c.value_hash)
                .await
                .unwrap()
                .as_ref(),
            Some(c)
        );
    }
    let mut code = auth_code(&signed_in, &sales, "code-alias");
    code.address_id = Some(shop.id);
    store.insert_auth_code(&code).await.unwrap();
    assert_eq!(
        store.auth_code_by_hash("code-alias").await.unwrap(),
        Some(code.clone())
    );

    // A session must name an address that exists.
    let mut dangling = content_session(store, &signed_in, &sales, "c-dangling").await;
    dangling.at = Some(SessionAddress {
        space_id: sales.id,
        address_id: openseat_types::id::AddressId::new(),
    });
    assert_eq!(
        store.insert_content_session(&dangling).await,
        Err(StoreError::InUse)
    );

    // Removing the alias ends the sessions and codes issued for it, and
    // no other.
    store
        .delete_address(sales.id, "shop", T0 + 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        store.content_session_by_hash("c-alias").await.unwrap(),
        None
    );
    assert_eq!(store.auth_code_by_hash("code-alias").await.unwrap(), None);
    assert!(
        store
            .content_session_by_hash("c-name")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .content_session_by_hash("c-host")
            .await
            .unwrap()
            .is_some()
    );

    // Ending the sessions of a space leaves the one of the content host:
    // it belongs to no space, and access is decided on each request.
    assert_eq!(
        store
            .delete_content_sessions_of_space(sales.id)
            .await
            .unwrap(),
        1
    );
    assert!(
        store
            .content_session_by_hash("c-host")
            .await
            .unwrap()
            .is_some()
    );
    // It ends with the sign-in session it was made from.
    store.delete_session(signed_in.id).await.unwrap();
    assert_eq!(store.content_session_by_hash("c-host").await.unwrap(), None);
}

/// Stage 3b: a space without a type, external names and numbers.
pub async fn typeless_spaces_and_external_names<S: Store>(store: &S) {
    let ada = user("ada");
    let bob = user("bob");
    store.insert_user(&ada).await.unwrap();
    store.insert_user(&bob).await.unwrap();

    // A space without a type reads back without one, and takes one later.
    let mut bare = space("bare", &ada);
    bare.content_type = String::new();
    store.insert_space(&bare).await.unwrap();
    let stored = store.space(bare.id).await.unwrap().unwrap();
    assert!(!stored.has_type());
    assert_eq!(stored, bare);
    let mut typed = stored.clone();
    typed.content_type = "script-bash".to_owned();
    typed.kind = crate::model::SpaceKind::Job;
    let typed = store.update_space(&typed).await.unwrap();
    assert_eq!(store.space(bare.id).await.unwrap().unwrap(), typed);

    let named = |name: &str, owner: &crate::model::User, external: &str| {
        let mut s = space(name, owner);
        s.external = Some(crate::model::External {
            name: external.to_owned(),
            id: 0,
        });
        s
    };
    let report = named("report", &ada, "My report");
    store.insert_space(&report).await.unwrap();
    let first = store.space(report.id).await.unwrap().unwrap();
    let first_id = first.external.as_ref().unwrap().id;
    assert!(first_id > 0);
    assert_eq!(first.external.as_ref().unwrap().name, "My report");
    // A repeat of the insert is no error, whatever number it carries.
    store.insert_space(&report).await.unwrap();
    // The same owner cannot use the name twice; another owner can.
    assert_eq!(
        store
            .insert_space(&named("report-2", &ada, "My report"))
            .await,
        Err(StoreError::ExternalNameTaken)
    );
    assert_eq!(store.space_by_name("report-2").await.unwrap(), None);
    let bobs = named("report-bob", &bob, "My report");
    store.insert_space(&bobs).await.unwrap();
    // Empty names are not unique.
    let e1 = named("empty-1", &ada, "");
    let e2 = named("empty-2", &ada, "");
    store.insert_space(&e1).await.unwrap();
    store.insert_space(&e2).await.unwrap();
    let mut ids = Vec::new();
    for s in [&report, &bobs, &e1, &e2] {
        ids.push(
            store
                .space(s.id)
                .await
                .unwrap()
                .unwrap()
                .external
                .unwrap()
                .id,
        );
    }
    let mut distinct = ids.clone();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(distinct.len(), ids.len(), "{ids:?}");
    // A number is never given again, also after its space is gone.
    let gone = store.space(e2.id).await.unwrap().unwrap();
    store.delete_space(gone.id, gone.revision).await.unwrap();
    let after = named("after", &ada, "");
    store.insert_space(&after).await.unwrap();
    let next = store
        .space(after.id)
        .await
        .unwrap()
        .unwrap()
        .external
        .unwrap()
        .id;
    assert!(ids.iter().all(|id| *id < next), "{ids:?} then {next}");
    // A space without an external name has none.
    assert_eq!(store.space(bare.id).await.unwrap().unwrap().external, None);
}

/// Stage 3b: held foreign bundles and deployments that convert them.
pub async fn foreign_bundles<S: Store>(store: &S) {
    use crate::model::ForeignBundle;
    use openseat_types::id::ForeignBundleId;
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    let held = |n: i64| ForeignBundle {
        id: ForeignBundleId::new(),
        created_at: T0 + n,
        space_id: sales.id,
        format: "connect".to_owned(),
        size: 100 + n,
        uploaded_by: ada.id,
        expires_at: T0 + n + 3_600_000,
    };
    const MAX: usize = 3;
    let one = held(1);
    assert_eq!(store.put_foreign_bundle(&one, &[], MAX).await.unwrap(), []);
    // A repeat replaces nothing.
    assert_eq!(store.put_foreign_bundle(&one, &[], MAX).await.unwrap(), []);
    assert_eq!(
        store.foreign_bundle(one.id).await.unwrap(),
        Some(one.clone())
    );
    // The same person's next upload replaces the first.
    let two = held(2);
    assert_eq!(
        store.put_foreign_bundle(&two, &[], MAX).await.unwrap(),
        std::slice::from_ref(&one)
    );
    assert_eq!(store.foreign_bundle(one.id).await.unwrap(), None);
    assert_eq!(
        store.held_foreign_bundles(sales.id).await.unwrap(),
        std::slice::from_ref(&two)
    );
    assert_eq!(
        store.list_foreign_bundles().await.unwrap(),
        std::slice::from_ref(&two)
    );
    // Another person's upload replaces none of them.
    let bea = user("bea");
    store.insert_user(&bea).await.unwrap();
    let theirs = ForeignBundle {
        uploaded_by: bea.id,
        ..held(5)
    };
    assert_eq!(
        store.put_foreign_bundle(&theirs, &[], MAX).await.unwrap(),
        []
    );
    // One that a deployment needs is kept beside the next.
    let next = held(6);
    assert_eq!(
        store
            .put_foreign_bundle(&next, &[two.id], MAX)
            .await
            .unwrap(),
        []
    );
    assert_eq!(
        store.held_foreign_bundles(sales.id).await.unwrap(),
        [two.clone(), theirs.clone(), next.clone()]
    );
    // Full: a third person cannot add one, and nothing changes.
    let cleo = user("cleo");
    store.insert_user(&cleo).await.unwrap();
    let full = ForeignBundle {
        uploaded_by: cleo.id,
        ..held(7)
    };
    assert_eq!(
        store.put_foreign_bundle(&full, &[], MAX).await,
        Err(StoreError::InProgress)
    );
    assert_eq!(store.held_foreign_bundles(sales.id).await.unwrap().len(), 3);
    // The same person replaces every one of theirs that is not kept.
    let last = held(8);
    assert_eq!(
        store.put_foreign_bundle(&last, &[], MAX).await.unwrap(),
        [two.clone(), next.clone()]
    );
    assert_eq!(
        store.held_foreign_bundles(sales.id).await.unwrap(),
        [theirs.clone(), last.clone()]
    );
    // `two` is put back for the deployment below.
    store
        .put_foreign_bundle(&two, &[last.id], MAX)
        .await
        .unwrap();
    assert!(store.delete_foreign_bundle(last.id).await.unwrap());
    assert!(store.delete_foreign_bundle(theirs.id).await.unwrap());
    let mut nowhere = held(3);
    nowhere.space_id = SpaceId::new();
    assert_eq!(
        store.put_foreign_bundle(&nowhere, &[], MAX).await,
        Err(StoreError::NotFound)
    );

    // A deployment of it has no bundle until its conversion stores one.
    let files = super::bundle(&sales, "sha256:cccc");
    store.insert_bundle(&files).await.unwrap();
    let mut converting = deployment(&files, &ada);
    converting.bundle_id = None;
    converting.foreign_bundle_id = Some(two.id);
    converting.keep_settings = true;
    store.lock_space(&converting).await.unwrap();
    assert_eq!(
        store.deployment(converting.id).await.unwrap(),
        Some(converting.clone())
    );
    let mut converted = converting.clone();
    converted.state = DeploymentState::Converting;
    let converted = store
        .update_deployment(&converted, DeploymentState::Queued)
        .await
        .unwrap();
    let mut planned = converted.clone();
    planned.bundle_id = Some(files.id);
    planned.state = DeploymentState::Planning;
    let planned = store
        .update_deployment(&planned, DeploymentState::Converting)
        .await
        .unwrap();
    assert_eq!(planned.bundle_id, Some(files.id));
    assert_eq!(planned.foreign_bundle_id, Some(two.id));
    assert!(planned.keep_settings);

    assert!(store.delete_foreign_bundle(two.id).await.unwrap());
    assert!(!store.delete_foreign_bundle(two.id).await.unwrap());
    // Deleting the space takes its held bundle with it.
    let late = ForeignBundle {
        created_at: T0 + 86_400_000,
        expires_at: T0 + 90_000_000,
        ..held(4)
    };
    store.put_foreign_bundle(&late, &[], MAX).await.unwrap();
    // The space remembers its last upload, without a new revision.
    let stored = store.space(sales.id).await.unwrap().unwrap();
    assert_eq!(stored.updated_at, late.created_at);
    assert_eq!(stored.revision, sales.revision);
    store
        .delete_space_cascade(stored.id, stored.revision)
        .await
        .unwrap();
    assert_eq!(store.list_foreign_bundles().await.unwrap(), []);
}

/// Stage 3b: several secrets set and removed as one change.
pub async fn secrets_changed_together<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    let set = |name: &str| SecretChange::Set {
        name: name.to_owned(),
        key_id: "key-1".to_owned(),
        ciphertext: b"x".to_vec(),
    };
    store
        .change_secret(sales.id, &set("OLD"), T0)
        .await
        .unwrap();
    let changes = [
        set("A"),
        set("B"),
        SecretChange::Delete {
            name: "OLD".to_owned(),
        },
        SecretChange::Delete {
            name: "NEVER_SET".to_owned(),
        },
    ];
    assert_eq!(
        store.change_secrets(sales.id, &changes, T0 + 1).await,
        Ok(2)
    );
    let names: Vec<String> = store
        .list_secrets(sales.id)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, ["A", "B"]);
    assert_eq!(
        store.space(sales.id).await.unwrap().unwrap().revision,
        sales.revision + 2
    );
    assert_eq!(
        store.change_secrets(SpaceId::new(), &changes, T0 + 2).await,
        Err(StoreError::NotFound)
    );
}

/// Stage 3b: a user's number, a token's form and a session's sign-in time.
pub async fn user_numbers_token_forms_and_sign_in_times<S: Store>(store: &S) {
    use openseat_types::api::tokens::TokenForm;
    let ada = user("ada");
    let bob = user("bob");
    store.insert_user(&ada).await.unwrap();
    store.insert_user(&bob).await.unwrap();
    let first = store.user_number(ada.id).await.unwrap().unwrap();
    let second = store.user_number(bob.id).await.unwrap().unwrap();
    assert!(first >= 1 && second > first, "{first} {second}");
    assert_eq!(store.user_number(UserId::new()).await.unwrap(), None);
    // The list gives each user with its number.
    let listed: Vec<(String, Option<i64>)> = store
        .list_users_numbered()
        .await
        .unwrap()
        .into_iter()
        .map(|(u, n)| (u.name, n))
        .collect();
    assert_eq!(
        listed,
        [
            ("ada".to_owned(), Some(first)),
            ("bob".to_owned(), Some(second))
        ]
    );
    // A number is never given again, even after its user is gone.
    let stored = store.user(bob.id).await.unwrap().unwrap();
    store.delete_user(bob.id, stored.revision).await.unwrap();
    let cy = user("cy");
    store.insert_user(&cy).await.unwrap();
    let third = store.user_number(cy.id).await.unwrap().unwrap();
    assert!(third > second, "{third} after {second}");
    // Inserting the same user again changes nothing of it.
    store.insert_user(&cy).await.unwrap();
    assert_eq!(store.user_number(cy.id).await.unwrap(), Some(third));

    let mut connect = token(&ada, "hash-connect");
    connect.form = TokenForm::Connect;
    store.insert_token(&connect).await.unwrap();
    let hub = token(&ada, "hash-hub");
    store.insert_token(&hub).await.unwrap();
    assert_eq!(
        store.token_by_hash("hash-connect").await.unwrap(),
        Some(connect.clone())
    );
    assert_eq!(
        store.token(hub.id).await.unwrap().map(|t| t.form),
        Some(TokenForm::Hub)
    );
    // A Connect key is known while it is stored, and after it is gone by
    // any way: revoked, purged after its expiry, deleted with its user. A
    // Hub token never is.
    assert!(store.connect_key_known("hash-connect").await.unwrap());
    assert!(!store.connect_key_known("hash-hub").await.unwrap());
    assert!(!store.connect_key_known("hash-never").await.unwrap());
    store.delete_token(connect.id).await.unwrap();
    store.delete_token(hub.id).await.unwrap();
    assert!(store.connect_key_known("hash-connect").await.unwrap());
    assert!(!store.connect_key_known("hash-hub").await.unwrap());
    let mut expiring = token(&ada, "hash-expiring");
    expiring.form = TokenForm::Connect;
    store.insert_token(&expiring).await.unwrap();
    store
        .delete_expired_tokens(expiring.expires_at)
        .await
        .unwrap();
    assert_eq!(store.token(expiring.id).await.unwrap(), None);
    assert!(store.connect_key_known("hash-expiring").await.unwrap());
    let mut of_cy = token(&cy, "hash-of-cy");
    of_cy.form = TokenForm::Connect;
    store.insert_token(&of_cy).await.unwrap();
    store.delete_credentials_of_user(cy.id).await.unwrap();
    assert!(store.connect_key_known("hash-of-cy").await.unwrap());

    let mut signed_in = session(&ada, "s-ada");
    signed_in.signed_in_at = Some(T0 - 5);
    store.insert_session(&signed_in).await.unwrap();
    store
        .touch_session(signed_in.id, T0 + 500, T0 + 5000)
        .await
        .unwrap();
    let read = store.session(signed_in.id).await.unwrap().unwrap();
    assert_eq!(read.signed_in_at, Some(T0 - 5), "a renewal keeps it");
    let mut old = session(&ada, "s-old");
    old.signed_in_at = None;
    store.insert_session(&old).await.unwrap();
    assert_eq!(
        store.session(old.id).await.unwrap().unwrap().signed_in_at,
        None
    );

    // A proof moves the session's `signed_in_at` forward, never back, for
    // the session's own user only, and changes nothing else of the row.
    assert!(store.prove_session(old.id, ada.id, T0 + 40).await.unwrap());
    let proved = store.session(old.id).await.unwrap().unwrap();
    assert_eq!(proved.signed_in_at, Some(T0 + 40));
    assert_eq!(
        (proved.revision, proved.expires_at),
        (old.revision, old.expires_at)
    );
    assert!(store.prove_session(old.id, ada.id, T0 + 10).await.unwrap());
    assert_eq!(
        store.session(old.id).await.unwrap().unwrap().signed_in_at,
        Some(T0 + 40),
        "an earlier proof arriving later does not move it back"
    );
    assert!(!store.prove_session(old.id, cy.id, T0 + 90).await.unwrap());
    assert!(
        !store
            .prove_session(SessionId::new(), ada.id, T0 + 90)
            .await
            .unwrap()
    );
    assert_eq!(
        store.session(old.id).await.unwrap().unwrap().signed_in_at,
        Some(T0 + 40)
    );
}

/// A version deleted first is refused by every write that would make it
/// active, and so is a version of another space; the space keeps the
/// version it had. A space is never inserted with an active version.
pub async fn a_deleted_version_is_never_made_active<S: Store>(store: &S) {
    use super::runs::job_plan;
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let mut report = space("report", &ada);
    report.kind = crate::model::SpaceKind::Job;
    report.content_type = "quarto".to_owned();
    store.insert_space(&report).await.unwrap();
    let other = space("other", &ada);
    store.insert_space(&other).await.unwrap();
    let files = bundle(&report, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let elsewhere = bundle(&other, "sha256:aaaa");
    store.insert_bundle(&elsewhere).await.unwrap();
    let job = |of: &crate::model::Bundle| {
        let mut v = version(of);
        v.plan = job_plan();
        v
    };
    let kept = store.insert_version(&job(&files)).await.unwrap();
    let gone = store.insert_version(&job(&files)).await.unwrap();
    let foreign = store.insert_version(&job(&elsewhere)).await.unwrap();
    let mut active = store.space(report.id).await.unwrap().unwrap();
    active.active_version_id = Some(kept.id);
    store.activate_job_version(&active, None).await.unwrap();
    store.delete_version(gone.id, T0 + 1).await.unwrap();

    let read = store.space(report.id).await.unwrap().unwrap();
    for target in [gone.id, foreign.id] {
        let mut next = read.clone();
        next.active_version_id = Some(target);
        next.updated_at = T0 + 2;
        assert_eq!(
            store.update_space(&next).await,
            Err(StoreError::NotFound),
            "update_space"
        );
        assert_eq!(
            store.activate_job_version(&next, None).await,
            Err(StoreError::NotFound),
            "activate_job_version"
        );
        assert_eq!(
            store
                .activate_job_version_with(&next, None, &[])
                .await
                .map(|done| done.space),
            Err(StoreError::NotFound),
            "activate_job_version_with"
        );
        assert_eq!(store.space(report.id).await.unwrap(), Some(read.clone()));
    }
    // A write that leaves the active version as it is needs no check, and
    // one to a stored version of the space passes.
    let mut titled = read.clone();
    titled.title = Some("Report".to_owned());
    let titled = store.update_space(&titled).await.unwrap();
    assert_eq!(titled.active_version_id, Some(kept.id));

    // A space inserted with an active version is refused: no version of
    // it can be stored yet, and one of another space is not its own.
    for target in [kept.id, foreign.id, gone.id] {
        let mut born = space("born", &ada);
        born.active_version_id = Some(target);
        assert_eq!(
            store.insert_space(&born).await,
            Err(StoreError::NotFound),
            "insert_space"
        );
        assert_eq!(store.space(born.id).await.unwrap(), None);
        assert_eq!(store.space_by_name("born").await.unwrap(), None);
    }
}

/// The dashboard's codes and tokens (design `dashboard.md`, §4).
pub async fn dashboard_tokens<S: Store>(store: &S) {
    use crate::model::{AuthCodeId, DashboardBinding, DashboardCode, DashboardIssue, Session};
    use openseat_types::api::tokens::TokenForm;
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let laptop = session(&ada, "d-laptop");
    let phone = session(&ada, "d-phone");
    store.insert_session(&laptop).await.unwrap();
    store.insert_session(&phone).await.unwrap();
    let code = |of: &Session, hash: &str| DashboardCode {
        id: AuthCodeId::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        code_hash: hash.to_owned(),
        challenge_hash: "challenge".to_owned(),
        session_id: of.id,
        expires_at: T0 + 60_000,
        used_at: None,
    };
    let dashboard_token = |hash: &str| {
        let mut t = token(&ada, hash);
        t.form = TokenForm::Dashboard;
        t
    };

    // A code is used once, and only before it expires.
    let c1 = code(&laptop, "dc-1");
    let mut stale = code(&laptop, "dc-old");
    stale.expires_at = T0 + 10;
    for c in [&c1, &stale, &c1] {
        store.insert_dashboard_code(c).await.unwrap();
    }
    assert_eq!(store.use_dashboard_code("dc-0", T0).await.unwrap(), None);
    assert_eq!(
        store.use_dashboard_code("dc-old", T0 + 10).await.unwrap(),
        None
    );
    let used = store
        .use_dashboard_code("dc-1", T0 + 5)
        .await
        .unwrap()
        .expect("an unused code is given out");
    assert_eq!((used.used_at, used.revision), (Some(T0 + 5), 2));
    assert_eq!((used.id, used.session_id), (c1.id, laptop.id));
    assert_eq!(used.challenge_hash, "challenge");
    assert_eq!(
        store.use_dashboard_code("dc-1", T0 + 6).await.unwrap(),
        None
    );

    // A token is stored with its binding, as a token of its own form.
    let first = dashboard_token("dt-1");
    assert_eq!(
        store
            .issue_dashboard_token(&first, laptop.id, None, T0)
            .await
            .unwrap(),
        DashboardIssue::Issued
    );
    assert_eq!(
        store.token_by_hash("dt-1").await.unwrap().unwrap().form,
        TokenForm::Dashboard
    );
    assert_eq!(
        store.dashboard_binding(first.id).await.unwrap(),
        Some(DashboardBinding {
            token_id: first.id,
            session_id: laptop.id,
            replaced_at: None
        })
    );
    assert_eq!(store.dashboard_binding(TokenId::new()).await.unwrap(), None);

    // A successor replaces it, once. A second successor for the same token
    // is not stored, and neither is one for another session's token.
    let second = dashboard_token("dt-2");
    assert_eq!(
        store
            .issue_dashboard_token(&second, laptop.id, Some(first.id), T0 + 7)
            .await
            .unwrap(),
        DashboardIssue::Issued
    );
    let binding = store.dashboard_binding(first.id).await.unwrap().unwrap();
    assert_eq!(binding.replaced_at, Some(T0 + 7));
    let again = dashboard_token("dt-3");
    assert_eq!(
        store
            .issue_dashboard_token(&again, laptop.id, Some(first.id), T0 + 8)
            .await
            .unwrap(),
        DashboardIssue::NotCurrent
    );
    assert_eq!(store.token_by_hash("dt-3").await.unwrap(), None);
    assert_eq!(store.dashboard_binding(again.id).await.unwrap(), None);
    let elsewhere = dashboard_token("dt-4");
    assert_eq!(
        store
            .issue_dashboard_token(&elsewhere, phone.id, Some(second.id), T0 + 9)
            .await
            .unwrap(),
        DashboardIssue::NotCurrent
    );
    assert_eq!(
        store
            .dashboard_binding(second.id)
            .await
            .unwrap()
            .unwrap()
            .replaced_at,
        None
    );

    // Ending a session's tokens takes the replaced ones too, and no other
    // session's.
    let theirs = dashboard_token("dt-5");
    store
        .issue_dashboard_token(&theirs, phone.id, None, T0)
        .await
        .unwrap();
    assert_eq!(store.end_dashboard_tokens(laptop.id).await.unwrap(), 2);
    assert_eq!(store.token_by_hash("dt-1").await.unwrap(), None);
    assert_eq!(store.token_by_hash("dt-2").await.unwrap(), None);
    assert_eq!(store.dashboard_binding(first.id).await.unwrap(), None);
    assert_eq!(store.dashboard_binding(second.id).await.unwrap(), None);
    assert!(store.dashboard_binding(theirs.id).await.unwrap().is_some());
    assert_eq!(store.end_dashboard_tokens(laptop.id).await.unwrap(), 0);

    // Deleting a session takes its codes, its tokens and their bindings.
    let c2 = code(&phone, "dc-2");
    store.insert_dashboard_code(&c2).await.unwrap();
    store.delete_session(phone.id).await.unwrap();
    assert_eq!(
        store.use_dashboard_code("dc-2", T0 + 1).await.unwrap(),
        None
    );
    assert_eq!(store.token_by_hash("dt-5").await.unwrap(), None);
    assert_eq!(store.dashboard_binding(theirs.id).await.unwrap(), None);

    // The clean-up: expired codes, and bindings of tokens that are gone.
    let third = dashboard_token("dt-6");
    store
        .issue_dashboard_token(&third, laptop.id, None, T0)
        .await
        .unwrap();
    store.delete_token(third.id).await.unwrap();
    assert!(store.dashboard_binding(third.id).await.unwrap().is_some());
    assert_eq!(store.delete_expired_dashboard(T0 + 9).await.unwrap(), 1);
    assert_eq!(store.dashboard_binding(third.id).await.unwrap(), None);
    assert_eq!(store.delete_expired_dashboard(T0 + 10).await.unwrap(), 1);
    assert_eq!(
        store.delete_expired_dashboard(T0 + 60_000).await.unwrap(),
        1
    );
    assert_eq!(
        store.delete_expired_dashboard(T0 + 60_000).await.unwrap(),
        0
    );

    // At most ten unused codes a session: the oldest goes (DB-25 (6)).
    let cap = crate::repo::MAX_UNUSED_DASHBOARD_CODES;
    let busy = session(&ada, "d-busy");
    store.insert_session(&busy).await.unwrap();
    for n in 0..cap + 2 {
        let mut c = code(&busy, &format!("cap-{n}"));
        c.created_at = T0 + n;
        c.expires_at = T0 + 600_000;
        store.insert_dashboard_code(&c).await.unwrap();
    }
    for n in 0..2 {
        assert_eq!(
            store
                .use_dashboard_code(&format!("cap-{n}"), T0 + 100)
                .await
                .unwrap(),
            None,
            "code {n} is among the oldest and is gone"
        );
    }
    for n in 2..cap + 2 {
        assert!(
            store
                .use_dashboard_code(&format!("cap-{n}"), T0 + 100)
                .await
                .unwrap()
                .is_some(),
            "code {n} is among the newest ten"
        );
    }
}

/// Reviews (D3a3): at most so many wait for one session; a review is used
/// once, by its own session, before it expires; it ends with its session.
pub async fn reviews<S: Store>(store: &S) {
    use crate::model::{Review, Session};
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let laptop = session(&ada, "r-laptop");
    let phone = session(&ada, "r-phone");
    store.insert_session(&laptop).await.unwrap();
    store.insert_session(&phone).await.unwrap();
    let space_id = SpaceId::new();
    let review = |id: &str, of: &Session| Review {
        id: id.to_owned(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        session_id: of.id,
        user_id: ada.id,
        space_id,
        space_name: "report".to_owned(),
        space_revision: 3,
        return_to: "/spaces/report".to_owned(),
        changes: "[]".to_owned(),
        from_addr: "192.0.2.1".to_owned(),
        expires_at: T0 + 300_000,
        used_at: None,
        outcome: None,
    };

    // Two wait at most; a third is not stored; another session has its own.
    assert!(
        store
            .insert_review(&review("rv-1", &laptop), 2, T0)
            .await
            .unwrap()
    );
    assert!(
        store
            .insert_review(&review("rv-2", &laptop), 2, T0)
            .await
            .unwrap()
    );
    assert!(
        !store
            .insert_review(&review("rv-3", &laptop), 2, T0)
            .await
            .unwrap()
    );
    assert!(store.review("rv-3").await.unwrap().is_none());
    assert!(
        store
            .insert_review(&review("rv-4", &phone), 2, T0)
            .await
            .unwrap()
    );
    // One that expired, or was used, no longer counts as waiting.
    let mut later = review("rv-5", &laptop);
    later.expires_at = T0 + 600_000;
    assert!(store.insert_review(&later, 2, T0 + 300_000).await.unwrap());

    // Used once, by its own session only, and before it expires.
    assert_eq!(
        store.review("rv-1").await.unwrap(),
        Some(review("rv-1", &laptop))
    );
    assert_eq!(
        store.use_review("rv-1", phone.id, T0 + 1).await.unwrap(),
        None
    );
    assert_eq!(
        store.use_review("rv-0", laptop.id, T0 + 1).await.unwrap(),
        None
    );
    assert_eq!(
        store
            .use_review("rv-2", laptop.id, T0 + 300_000)
            .await
            .unwrap(),
        None
    );
    let used = store
        .use_review("rv-1", laptop.id, T0 + 5)
        .await
        .unwrap()
        .expect("an unused review is given out");
    assert_eq!((used.used_at, used.revision), (Some(T0 + 5), 2));
    assert_eq!(
        store.use_review("rv-1", laptop.id, T0 + 6).await.unwrap(),
        None
    );
    store.finish_review("rv-1", "done", T0 + 7).await.unwrap();
    let done = store.review("rv-1").await.unwrap().unwrap();
    assert_eq!((done.outcome.as_deref(), done.revision), (Some("done"), 3));

    // Expired ones are deleted, and the others stay.
    assert_eq!(store.delete_expired_reviews(T0 + 300_000).await.unwrap(), 3);
    assert!(store.review("rv-2").await.unwrap().is_none());
    assert!(store.review("rv-5").await.unwrap().is_some());

    // What ran out unused is emptied at once, what waits keeps its changes
    // (DB-26 (6)), and a second call finds nothing more.
    let mut sealed = review("rv-sealed", &phone);
    sealed.changes = r#"[{"kind":"secret_set","sealed":"x"}]"#.to_owned();
    sealed.expires_at = T0 + 1_000;
    let mut waiting = review("rv-waiting", &phone);
    waiting.changes = sealed.changes.clone();
    assert!(store.insert_review(&sealed, 5, T0).await.unwrap());
    assert!(store.insert_review(&waiting, 5, T0).await.unwrap());
    assert_eq!(store.empty_expired_reviews(T0 + 2_000).await.unwrap(), 1);
    assert_eq!(
        store.review("rv-sealed").await.unwrap().unwrap().changes,
        "[]"
    );
    assert_eq!(
        store.review("rv-waiting").await.unwrap().unwrap().changes,
        waiting.changes
    );
    assert_eq!(store.empty_expired_reviews(T0 + 2_000).await.unwrap(), 0);

    // The proof of a strong review (D3a4): for a review that waits, of this
    // session and this user, replaced by a later one, and gone with the
    // review or the session.
    let mut strong = review("rv-strong", &phone);
    strong.expires_at = T0 + 100_000;
    assert!(store.insert_review(&strong, 9, T0).await.unwrap());
    let other_user = user("grace");
    store.insert_user(&other_user).await.unwrap();
    assert!(
        !store
            .prove_review("rv-strong", laptop.id, ada.id, T0 + 1)
            .await
            .unwrap()
    );
    assert!(
        !store
            .prove_review("rv-strong", phone.id, other_user.id, T0 + 1)
            .await
            .unwrap()
    );
    assert!(
        !store
            .prove_review("rv-missing", phone.id, ada.id, T0 + 1)
            .await
            .unwrap()
    );
    assert!(
        !store
            .prove_review("rv-strong", phone.id, ada.id, T0 + 200_000)
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .review_proof("rv-strong", phone.id, ada.id)
            .await
            .unwrap(),
        None
    );
    assert!(
        store
            .prove_review("rv-strong", phone.id, ada.id, T0 + 2)
            .await
            .unwrap()
    );
    assert!(
        store
            .prove_review("rv-strong", phone.id, ada.id, T0 + 3)
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .review_proof("rv-strong", phone.id, ada.id)
            .await
            .unwrap(),
        Some(T0 + 3)
    );
    // Another session or user does not see it.
    assert_eq!(
        store
            .review_proof("rv-strong", laptop.id, ada.id)
            .await
            .unwrap(),
        None
    );
    // A used review takes no proof.
    store
        .use_review("rv-strong", phone.id, T0 + 4)
        .await
        .unwrap()
        .expect("used");
    assert!(
        !store
            .prove_review("rv-strong", phone.id, ada.id, T0 + 5)
            .await
            .unwrap()
    );
    // It goes with the review, at the sweep.
    store.delete_expired_reviews(T0 + 200_000).await.unwrap();
    assert_eq!(
        store
            .review_proof("rv-strong", phone.id, ada.id)
            .await
            .unwrap(),
        None
    );
    let mut again = review("rv-again", &phone);
    again.expires_at = T0 + 100_000;
    assert!(store.insert_review(&again, 9, T0).await.unwrap());
    assert!(
        store
            .prove_review("rv-again", phone.id, ada.id, T0 + 1)
            .await
            .unwrap()
    );
    // A review that was used and has no outcome keeps its sealed value
    // only until a Hub starts; one that ended, and one that waits, are left
    // alone (DB-28).
    let mut running = review("rv-running", &phone);
    running.changes = sealed.changes.clone();
    let mut ended = review("rv-ended", &phone);
    ended.changes = sealed.changes.clone();
    assert!(store.insert_review(&running, 9, T0).await.unwrap());
    assert!(store.insert_review(&ended, 9, T0).await.unwrap());
    assert!(
        store
            .use_review("rv-running", phone.id, T0 + 10)
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        store
            .use_review("rv-ended", phone.id, T0 + 10)
            .await
            .unwrap()
            .is_some()
    );
    store
        .finish_review("rv-ended", "done", T0 + 11)
        .await
        .unwrap();
    assert_eq!(store.empty_running_reviews().await.unwrap(), 1);
    assert_eq!(
        store.review("rv-running").await.unwrap().unwrap().changes,
        "[]"
    );
    assert_eq!(
        store.review("rv-waiting").await.unwrap().unwrap().changes,
        waiting.changes
    );
    assert_eq!(store.empty_running_reviews().await.unwrap(), 0);

    // A review ends with its session.
    store.delete_session(phone.id).await.unwrap();
    assert_eq!(
        store
            .review_proof("rv-again", phone.id, ada.id)
            .await
            .unwrap(),
        None
    );
    assert!(store.review("rv-4").await.unwrap().is_none());
    assert!(store.review("rv-5").await.unwrap().is_some());
}

/// An environment of one program is written and read back as it is: its kind
/// is stored as the word `rust_cargo`, `prebuilt_binary` or `elixir_mix`, and
/// it is private to its space.
pub async fn rust_environment<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = space("sales", &ada);
    store.insert_space(&sales).await.unwrap();
    for (key, kind) in [
        ("key-rust", EnvironmentKind::RustCargo),
        ("key-prebuilt", EnvironmentKind::PrebuiltBinary),
        ("key-elixir", EnvironmentKind::ElixirMix),
    ] {
        let mut row = environment(key);
        row.kind = kind;
        row.private_space_id = Some(sales.id);
        store.insert_environment(&row).await.unwrap();
        assert_eq!(store.environment(row.id).await.unwrap(), Some(row.clone()));
        assert_eq!(
            store.environment_by_key(key).await.unwrap(),
            Some(row.clone())
        );
        let ready = store
            .set_environment_state(row.id, 1, EnvironmentState::Ready, Some(4_096), T0 + 1)
            .await
            .unwrap();
        assert_eq!(
            (ready.kind, ready.state, ready.size),
            (kind, EnvironmentState::Ready, Some(4_096))
        );
        store.delete_environment(row.id, 2).await.unwrap();
        assert_eq!(store.environment_by_key(key).await.unwrap(), None);
    }
}

/// A kind of environment this release does not know is read as `Unknown`,
/// listed, and never offered to the clean-up; it cannot be written.
#[cfg(feature = "testing")]
pub async fn an_environment_kind_this_release_does_not_know_is_read_listed_and_kept(
    store: &crate::HubStore,
) {
    use crate::model::Environment;
    use crate::repo::EnvironmentRepo;
    let known = environment("key-known");
    let future = environment("key-future");
    store.insert_environment(&known).await.unwrap();
    store.insert_environment(&future).await.unwrap();
    crate::testing_roles::write_environment_kind(store, future.id, "prebuilt_binary_future")
        .await
        .unwrap();

    let read = store.environment(future.id).await.unwrap().unwrap();
    assert_eq!(read.kind, EnvironmentKind::Unknown);
    assert_eq!(read.kind.as_stored(), None);
    assert!(!read.kind.is_known());
    assert_eq!(
        store
            .environment_by_key("key-future")
            .await
            .unwrap()
            .map(|e| e.kind),
        Some(EnvironmentKind::Unknown)
    );
    // Listed with the others.
    let mut listed: Vec<String> = store
        .list_environments_in_state(EnvironmentState::Building)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.key)
        .collect();
    listed.sort();
    assert_eq!(listed, ["key-future", "key-known"]);
    // The clean-up is offered the one it can handle, and never the other,
    // however old it is.
    let unused: Vec<String> = store
        .list_environments_unused_since(T0 + 1_000_000)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.key)
        .collect();
    assert_eq!(unused, ["key-known"]);
    // Its state may change, and its kind stays as it was written.
    let moved = store
        .set_environment_state(future.id, 1, EnvironmentState::Ready, Some(7), T0 + 2)
        .await
        .unwrap();
    assert_eq!(moved.kind, EnvironmentKind::Unknown);
    // It is not written back by this release.
    assert!(matches!(
        store
            .insert_environment(&Environment {
                id: EnvironmentId::new(),
                key: "key-other".into(),
                ..read
            })
            .await,
        Err(StoreError::Invalid(_))
    ));
}
