//! The generation of a space's Cargo caches.

use super::{space, user};
use crate::model::{Space, User};
use crate::repo::{Store, StoreError};
use openseat_types::id::SpaceId;

async fn stored<S: Store>(store: &S, owner: &User, name: &str) -> Space {
    let made = space(name, owner);
    store.insert_space(&made).await.unwrap();
    store.space(made.id).await.unwrap().unwrap()
}

/// 0 without a row, then 1 and 2; another space keeps its own; the space's
/// row is as it was; and the number goes with the space, whichever way the
/// space is deleted.
pub async fn a_generation_starts_at_zero_and_only_grows<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = stored(store, &ada, "sales").await;
    let api = stored(store, &ada, "api-1").await;
    let now = async |space: SpaceId| store.cargo_cache_generation(space).await.unwrap();
    let next = async |space: SpaceId| store.next_cargo_cache_generation(space).await.unwrap();
    assert_eq!(now(sales.id).await, 0);
    assert_eq!(next(sales.id).await, 1);
    assert_eq!(now(sales.id).await, 1);
    assert_eq!(next(sales.id).await, 2);
    assert_eq!(now(sales.id).await, 2);
    assert_eq!(now(api.id).await, 0);
    assert_eq!(next(api.id).await, 1);
    // No revision moved: an approval or a change in hand is not withdrawn.
    assert_eq!(store.space(sales.id).await.unwrap(), Some(sales.clone()));

    // A space that is not there has none and gets none.
    let nobody = SpaceId::new();
    assert_eq!(now(nobody).await, 0);
    assert_eq!(
        store.next_cargo_cache_generation(nobody).await,
        Err(StoreError::NotFound)
    );

    store
        .delete_space_cascade(sales.id, sales.revision)
        .await
        .unwrap();
    assert_eq!(now(sales.id).await, 0);
    assert_eq!(now(api.id).await, 1);
    store.delete_space(api.id, api.revision).await.unwrap();
    assert_eq!(now(api.id).await, 0);
}

/// A build older than migration 43 deletes a space without naming this
/// table: the space goes, its generation with it, and another's stays.
#[cfg(feature = "testing")]
pub async fn an_older_build_deletes_a_space_with_a_generation(store: &crate::HubStore) {
    use crate::repo::{CargoCacheRepo, UserRepo};
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = stored(store, &ada, "sales").await;
    let api = stored(store, &ada, "api-1").await;
    for id in [sales.id, api.id] {
        assert_eq!(store.next_cargo_cache_generation(id).await, Ok(1));
    }
    crate::testing_galaxies::delete_space_as_before_42(store, sales.id)
        .await
        .unwrap();
    assert_eq!(store.cargo_cache_generation(sales.id).await, Ok(0));
    assert_eq!(store.cargo_cache_generation(api.id).await, Ok(1));
}
