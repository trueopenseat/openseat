//! The values the Hub makes for spaces: stored once, beside the secrets
//! and never as one of them.

use super::concurrency::{Rounds, at_once};
use super::{T0, space, user};
use crate::model::{GeneratedValue, SecretChange, Space, User};
use crate::repo::{GeneratedRepo, Store, StoreError};
use crate::{HubStore, testing_galaxies};
use openseat_types::id::SpaceId;

const NAME: &str = "SECRET_KEY_BASE";
const WRITERS: usize = 16;

/// A sealed value of a space, told from another by `sealed`.
pub fn generated(space: SpaceId, name: &str, sealed: &[u8]) -> GeneratedValue {
    GeneratedValue {
        space_id: space,
        name: name.to_owned(),
        created_at: T0 + 1,
        key_id: "key-1".to_owned(),
        ciphertext: sealed.to_vec(),
    }
}

async fn stored<S: Store>(store: &S, owner: &User, name: &str) -> Space {
    let made = space(name, owner);
    store.insert_space(&made).await.unwrap();
    store.space(made.id).await.unwrap().unwrap()
}

/// A second insert answers `false` and changes nothing; the value is none
/// of the space's secrets; it is sealed again only from the key it has;
/// and it goes with the space, whichever way the space is deleted.
pub async fn a_generated_value_is_stored_once<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let sales = stored(store, &ada, "sales").await;
    let api = stored(store, &ada, "api-1").await;
    let late = stored(store, &ada, "late").await;
    assert_eq!(store.generated_values(sales.id).await.unwrap(), []);
    assert_eq!(store.list_all_generated_values().await.unwrap(), []);

    let first = generated(sales.id, NAME, &[0, 255, 39, 0, 10]);
    assert!(
        store
            .insert_generated_value_if_absent(&first)
            .await
            .unwrap()
    );
    let second = GeneratedValue {
        created_at: T0 + 9,
        key_id: "key-2".to_owned(),
        ..generated(sales.id, NAME, b"another")
    };
    assert!(
        !store
            .insert_generated_value_if_absent(&second)
            .await
            .unwrap()
    );
    assert_eq!(
        store.generated_values(sales.id).await.unwrap(),
        std::slice::from_ref(&first)
    );

    // It is no secret of the space, and the space's row is as it was: no
    // revision moved, so no approval of an owner is withdrawn.
    assert_eq!(store.list_secrets(sales.id).await.unwrap(), []);
    assert_eq!(store.list_all_secrets().await.unwrap(), []);
    assert_eq!(store.space(sales.id).await.unwrap(), Some(sales.clone()));
    // A secret of the same name is beside it, and goes without it.
    let set = SecretChange::Set {
        name: NAME.to_owned(),
        key_id: "key-1".to_owned(),
        ciphertext: b"the publisher's".to_vec(),
    };
    store.change_secret(sales.id, &set, T0 + 2).await.unwrap();
    let delete = SecretChange::Delete {
        name: NAME.to_owned(),
    };
    store
        .change_secret(sales.id, &delete, T0 + 3)
        .await
        .unwrap();
    assert_eq!(
        store.generated_values(sales.id).await.unwrap(),
        std::slice::from_ref(&first)
    );

    // Each space and each name has its own, in the order of their names.
    let other = generated(sales.id, "ANOTHER", b"x");
    let theirs = generated(api.id, NAME, b"theirs");
    let last = generated(late.id, NAME, b"late");
    for value in [&other, &theirs, &last] {
        assert!(store.insert_generated_value_if_absent(value).await.unwrap());
    }
    assert_eq!(
        store.generated_values(sales.id).await.unwrap(),
        [other.clone(), first.clone()]
    );
    let mut all = vec![other.clone(), first.clone(), theirs.clone(), last.clone()];
    all.sort_by_key(|v| (v.space_id.to_string(), v.name.clone()));
    assert_eq!(store.list_all_generated_values().await.unwrap(), all);
    assert_eq!(
        store
            .insert_generated_value_if_absent(&generated(SpaceId::new(), NAME, b"x"))
            .await,
        Err(StoreError::NotFound)
    );

    // Sealed again: only while the key is the one the caller read.
    let reseal = async |old: &str, new: &str, sealed: &[u8]| {
        store
            .reseal_generated_value(sales.id, NAME, old, new, sealed)
            .await
            .unwrap()
    };
    assert!(!reseal("key-0", "key-2", b"no").await);
    assert!(reseal("key-1", "key-2", b"again").await);
    assert!(!reseal("key-1", "key-3", b"late").await);
    let again = GeneratedValue {
        key_id: "key-2".to_owned(),
        ciphertext: b"again".to_vec(),
        ..first
    };
    assert_eq!(
        store.generated_values(sales.id).await.unwrap(),
        [other, again]
    );
    assert_eq!(
        store.generated_values(api.id).await.unwrap(),
        std::slice::from_ref(&theirs)
    );

    // It goes with the space.
    let now = store.space(sales.id).await.unwrap().unwrap();
    store
        .delete_space_cascade(sales.id, now.revision)
        .await
        .unwrap();
    assert_eq!(store.generated_values(sales.id).await.unwrap(), []);
    store.delete_space(late.id, late.revision).await.unwrap();
    assert_eq!(store.list_all_generated_values().await.unwrap(), [theirs]);
}

/// A build older than migration 42 deletes a space without naming this
/// table: the space goes, its values with it, and another space's stay.
pub async fn an_older_build_deletes_a_space_with_a_value(store: &HubStore) {
    let ada = user("ada");
    crate::repo::UserRepo::insert_user(store, &ada)
        .await
        .unwrap();
    let sales = stored(store, &ada, "sales").await;
    let api = stored(store, &ada, "api-1").await;
    let theirs = generated(api.id, NAME, b"theirs");
    for value in [&generated(sales.id, NAME, b"made"), &theirs] {
        assert!(store.insert_generated_value_if_absent(value).await.unwrap());
    }
    testing_galaxies::delete_space_as_before_42(store, sales.id)
        .await
        .unwrap();
    assert_eq!(store.list_all_generated_values().await.unwrap(), [theirs]);
}

/// Round after round, many writers make the value of a space at once: one
/// stores its own, and every one of them then reads that one.
pub async fn a_value_made_at_once_is_one<S: Store + Clone + 'static>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    for round in Rounds::new() {
        let id = stored(store, &ada, &format!("s{round}")).await.id;
        let answers = at_once(WRITERS, |n| {
            let store = store.clone();
            let mine = generated(id, NAME, format!("of writer {n}").as_bytes());
            async move {
                let won = store.insert_generated_value_if_absent(&mine).await.unwrap();
                (won, mine, store.generated_values(id).await.unwrap())
            }
        })
        .await;
        let mut won = answers.iter().filter(|(won, _, _)| *won);
        let (_, kept, _) = won.next().expect("one is stored");
        assert!(won.next().is_none(), "round {round}: one is stored");
        for (_, _, read) in &answers {
            assert_eq!(read, std::slice::from_ref(kept), "round {round}");
        }
    }
}
