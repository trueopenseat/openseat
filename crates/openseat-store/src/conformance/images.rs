//! The `podman` kind's rows (stage 4.3, piece 4.3-D): container-side ids
//! of spaces (C76) and the images the Hub found (C81).

use super::{T0, bundle, space, user, version};
use crate::model::{ImageRow, ImageState};
use crate::repo::{Store, StoreError};
use openseat_types::id::SpaceId;

const FIRST: u32 = 10_000;
const LAST: u32 = 10_002;

/// The lowest free id, the space's own on a second call, `None` when the
/// range is exhausted, and a deleted space's id free again.
pub async fn container_uids_are_the_lowest_free<S: Store>(store: &S) {
    let owner = user("ada");
    store.insert_user(&owner).await.unwrap();
    let mut spaces = Vec::new();
    for name in ["one", "two", "three", "four"] {
        let made = space(name, &owner);
        store.insert_space(&made).await.unwrap();
        spaces.push(made);
    }
    let [one, two, three, four] = &spaces[..] else {
        unreachable!()
    };
    // None until something is prepared for the space.
    assert_eq!(store.container_uid(one.id).await.unwrap(), None);
    assert_eq!(
        store.space(one.id).await.unwrap().unwrap().container_uid,
        None
    );

    let alloc = |id: SpaceId| store.allocate_container_uid(id, FIRST, LAST);
    assert_eq!(alloc(one.id).await.unwrap(), Some(FIRST));
    // Stable: a second call gives the space's own id, and takes none.
    assert_eq!(alloc(one.id).await.unwrap(), Some(FIRST));
    // Also with another range: what is stored is the space's.
    assert_eq!(
        store
            .allocate_container_uid(one.id, 20_000, 20_010)
            .await
            .unwrap(),
        Some(FIRST)
    );
    assert_eq!(alloc(two.id).await.unwrap(), Some(FIRST + 1));
    assert_eq!(alloc(three.id).await.unwrap(), Some(FIRST + 2));
    // Exhausted.
    assert_eq!(alloc(four.id).await.unwrap(), None);
    assert_eq!(store.container_uid(four.id).await.unwrap(), None);
    // Read back with the space, and kept by a write of the space's row,
    // which never changes it.
    let stored = store.space(two.id).await.unwrap().unwrap();
    assert_eq!(stored.container_uid, Some(FIRST + 1));
    let mut changed = stored.clone();
    changed.title = Some("Two".to_owned());
    changed.container_uid = None;
    let written = store.update_space(&changed).await.unwrap();
    assert_eq!(written.container_uid, Some(FIRST + 1));
    assert_eq!(store.container_uid(two.id).await.unwrap(), Some(FIRST + 1));
    let listed = store.list_spaces().await.unwrap();
    assert!(
        listed
            .iter()
            .any(|s| s.id == three.id && s.container_uid == Some(FIRST + 2))
    );

    // A deleted space's id is free again, and the lowest free is taken.
    let two_now = store.space(two.id).await.unwrap().unwrap();
    store.delete_space(two.id, two_now.revision).await.unwrap();
    assert_eq!(alloc(four.id).await.unwrap(), Some(FIRST + 1));
    let one_now = store.space(one.id).await.unwrap().unwrap();
    store
        .delete_space_cascade(one.id, one_now.revision)
        .await
        .unwrap();
    let five = space("five", &owner);
    store.insert_space(&five).await.unwrap();
    assert_eq!(alloc(five.id).await.unwrap(), Some(FIRST));

    // A range of one id; a range that starts above every held id.
    let six = space("six", &owner);
    store.insert_space(&six).await.unwrap();
    assert_eq!(
        store
            .allocate_container_uid(six.id, FIRST + 2, FIRST + 2)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .allocate_container_uid(six.id, 30_000, 30_000)
            .await
            .unwrap(),
        Some(30_000)
    );

    // A space that does not exist, and a range turned round.
    assert_eq!(
        store.container_uid(SpaceId::new()).await,
        Err(StoreError::NotFound)
    );
    assert_eq!(
        store
            .allocate_container_uid(SpaceId::new(), FIRST, LAST)
            .await,
        Err(StoreError::NotFound)
    );
    assert!(matches!(
        store.allocate_container_uid(six.id, LAST, FIRST).await,
        Err(StoreError::Invalid(_))
    ));
}

/// Spaces allocated at once get distinct ids, the lowest of the range,
/// and those beyond it get none.
pub async fn container_uids_allocated_at_once_are_distinct<S: Store + Clone + 'static>(store: &S) {
    const SPACES: usize = 12;
    const IDS: u32 = 8;
    let owner = user("ada");
    store.insert_user(&owner).await.unwrap();
    let mut ids = Vec::new();
    for n in 0..SPACES {
        let made = space(&format!("space{n}"), &owner);
        store.insert_space(&made).await.unwrap();
        ids.push(made.id);
    }
    let mut calls = Vec::new();
    for id in ids.clone() {
        let store = store.clone();
        calls.push(tokio::spawn(async move {
            store
                .allocate_container_uid(id, FIRST, FIRST + IDS - 1)
                .await
                .unwrap()
        }));
    }
    let mut given = Vec::new();
    for call in calls {
        given.push(call.await.unwrap());
    }
    let mut uids: Vec<u32> = given.iter().flatten().copied().collect();
    uids.sort_unstable();
    assert_eq!(uids, (FIRST..FIRST + IDS).collect::<Vec<_>>(), "{given:?}");
    assert_eq!(
        given.iter().filter(|g| g.is_none()).count(),
        SPACES - IDS as usize
    );
    // What each call answered is what the store holds.
    for (id, answer) in ids.iter().zip(&given) {
        assert_eq!(store.container_uid(*id).await.unwrap(), *answer);
    }
}

pub fn image(id: &str, name: &str) -> ImageRow {
    ImageRow {
        image_id: id.to_owned(),
        name: name.to_owned(),
        backend: "containers".to_owned(),
        first_seen_at: T0,
        checked_at: T0,
        os: "ubuntu".to_owned(),
        os_version: "24.04".to_owned(),
        arch: "x86_64".to_owned(),
        interpreters: r#"{"python":[{"version":"3.12.3","path":"/usr/bin/python3.12"}]}"#
            .to_owned(),
        tools: r#"{"quarto":"/opt/quarto/bin/quarto"}"#.to_owned(),
        r_platform: None,
        state: ImageState::Usable,
        reason: None,
    }
}

/// Images recorded, read back, recorded again (only the check changes),
/// and counted by the versions that need them.
pub async fn images_are_recorded_and_counted<S: Store>(store: &S) {
    let a = "a".repeat(64);
    let b = "b".repeat(64);
    assert_eq!(store.image(&a).await.unwrap(), None);
    assert!(store.images("containers").await.unwrap().is_empty());
    let first = image(&a, "default");
    store.record_image(&first).await.unwrap();
    assert_eq!(store.image(&a).await.unwrap(), Some(first.clone()));
    let mut second = ImageRow {
        first_seen_at: T0 + 5,
        checked_at: T0 + 5,
        r_platform: Some("ubuntu-24.04".to_owned()),
        ..image(&b, "with-r")
    };
    store.record_image(&second).await.unwrap();
    let mut elsewhere = image(&"c".repeat(64), "default");
    elsewhere.backend = "other".to_owned();
    store.record_image(&elsewhere).await.unwrap();
    // Ordered by when first seen.
    assert_eq!(
        store.images("containers").await.unwrap(),
        [first.clone(), second.clone()]
    );
    assert_eq!(store.images("other").await.unwrap(), [elsewhere]);

    // Recorded again: the first record stays, but for the check.
    let again = ImageRow {
        name: "renamed".to_owned(),
        first_seen_at: T0 + 50,
        checked_at: T0 + 50,
        interpreters: "{}".to_owned(),
        state: ImageState::Unusable,
        reason: Some("python3.12 reports 3.12.4".to_owned()),
        ..second.clone()
    };
    store.record_image(&again).await.unwrap();
    second.checked_at = T0 + 50;
    second.state = ImageState::Unusable;
    second.reason = Some("python3.12 reports 3.12.4".to_owned());
    assert_eq!(store.image(&b).await.unwrap(), Some(second.clone()));

    // Counted by versions, and by the spaces those are of.
    assert_eq!(store.image_use(&a).await.unwrap(), (0, 0));
    let owner = user("ada");
    store.insert_user(&owner).await.unwrap();
    let one = space("one", &owner);
    let two = space("two", &owner);
    for s in [&one, &two] {
        store.insert_space(s).await.unwrap();
    }
    let one_files = bundle(&one, "one");
    let two_files = bundle(&two, "two");
    store.insert_bundle(&one_files).await.unwrap();
    store.insert_bundle(&two_files).await.unwrap();
    for (files, on) in [
        (&one_files, Some(&a)),
        (&one_files, Some(&a)),
        (&one_files, Some(&b)),
        (&two_files, Some(&a)),
        (&two_files, None),
    ] {
        let mut made = version(files);
        made.image_id = on.cloned();
        let stored = store.insert_version(&made).await.unwrap();
        assert_eq!(stored.image_id, made.image_id);
        assert_eq!(
            store.version(stored.id).await.unwrap().unwrap().image_id,
            made.image_id
        );
    }
    assert_eq!(store.image_use(&a).await.unwrap(), (3, 2));
    assert_eq!(store.image_use(&b).await.unwrap(), (1, 1));
    assert_eq!(store.image_use("unknown").await.unwrap(), (0, 0));
}
