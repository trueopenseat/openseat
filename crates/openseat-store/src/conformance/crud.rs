//! Reading and writing each kind of row.

use super::{T0, space, user};
use crate::model::ServerRole;
use crate::repo::{Store, StoreError};
use openseat_types::ErrorCode;
use openseat_types::event::Event;
use openseat_types::id::{SpaceId, UserId, VersionId};
use openseat_types::project::Visibility;
use openseat_types::units::Duration;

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
