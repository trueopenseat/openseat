//! The `podman` kind's rows (stage 4.3, piece 4.3-D): container-side ids
//! of spaces (C76, C125(1), C125(2)) and the images the Hub found on each
//! backend (C81, C125(6)).

use super::{T0, bundle, environment, space, user, version};
use crate::model::{ImageRow, ImageUseCount, Remain, RemainKind, StoredImageState, StoredUid};
use crate::repo::{Store, StoreError};
use openseat_types::event::Event;
use openseat_types::id::SpaceId;

const FIRST: u32 = 10_000;
const LAST: u32 = 10_002;

/// The lowest free id, the space's own on a second call and only inside
/// the range asked for, `None` when the range is exhausted.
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
    assert!(store.container_uids().await.unwrap().is_empty());

    let alloc = |id: SpaceId| store.allocate_container_uid(id, FIRST, LAST);
    assert_eq!(alloc(one.id).await.unwrap(), Some(FIRST));
    // Stable: a second call gives the space's own id, and takes none.
    assert_eq!(alloc(one.id).await.unwrap(), Some(FIRST));
    // Also with another range that holds it.
    assert_eq!(
        store
            .allocate_container_uid(one.id, FIRST, 20_000)
            .await
            .unwrap(),
        Some(FIRST)
    );
    // A range that does not hold the space's own id is refused, naming
    // the space and the id; nothing changes (C125(2)).
    match store.allocate_container_uid(one.id, 20_000, 20_010).await {
        Err(StoreError::UidOutsideRange(why)) => {
            assert!(why.contains(&one.id.to_string()), "{why}");
            assert!(why.contains(&FIRST.to_string()), "{why}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(store.container_uid(one.id).await.unwrap(), Some(FIRST));
    assert_eq!(alloc(two.id).await.unwrap(), Some(FIRST + 1));
    assert_eq!(alloc(three.id).await.unwrap(), Some(FIRST + 2));
    // Exhausted.
    assert_eq!(alloc(four.id).await.unwrap(), None);
    assert_eq!(store.container_uid(four.id).await.unwrap(), None);
    // A write of the space's row leaves its id alone.
    let mut changed = store.space(two.id).await.unwrap().unwrap();
    changed.title = Some("Two".to_owned());
    store.update_space(&changed).await.unwrap();
    assert_eq!(store.container_uid(two.id).await.unwrap(), Some(FIRST + 1));
    assert_eq!(
        store.container_uids().await.unwrap(),
        [
            StoredUid {
                space: one.id,
                uid: FIRST,
                releasing: false
            },
            StoredUid {
                space: two.id,
                uid: FIRST + 1,
                releasing: false
            },
            StoredUid {
                space: three.id,
                uid: FIRST + 2,
                releasing: false
            },
        ]
    );

    // A range of one id; a range that starts above every held id.
    let five = space("five", &owner);
    store.insert_space(&five).await.unwrap();
    assert_eq!(
        store
            .allocate_container_uid(five.id, FIRST + 2, FIRST + 2)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .allocate_container_uid(five.id, 30_000, 30_000)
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
        store.allocate_container_uid(five.id, LAST, FIRST).await,
        Err(StoreError::Invalid(_))
    ));
}

/// A deleted space's id is being released: it is still the space's, read
/// for the removal of its trees, and given to nobody until the step that
/// deletes the last row of remains for its data releases it (C125(1),
/// C132(1)). The plain deletions refuse a space that holds an id; the
/// deletion that leaves rows of remains writes a row of its data when the
/// caller gives none.
pub async fn a_deleted_space_s_id_is_held_until_it_is_released<S: Store>(store: &S) {
    let owner = user("ada");
    store.insert_user(&owner).await.unwrap();
    let names = ["one", "two", "three", "four"];
    let mut spaces = Vec::new();
    for name in names {
        let made = space(name, &owner);
        store.insert_space(&made).await.unwrap();
        spaces.push(made);
    }
    let [one, two, three, four] = &spaces[..] else {
        unreachable!()
    };
    let alloc = |id: SpaceId| store.allocate_container_uid(id, FIRST, LAST);
    assert_eq!(alloc(one.id).await.unwrap(), Some(FIRST));
    assert_eq!(alloc(two.id).await.unwrap(), Some(FIRST + 1));
    let data = |space: &crate::model::Space, backend: Option<&str>| {
        Remain::new(
            space.id,
            space.name.as_str(),
            backend,
            RemainKind::Data,
            None,
            T0,
        )
    };

    // The plain deletions refuse a space that holds an id.
    let at = store.space(one.id).await.unwrap().unwrap().revision;
    assert!(matches!(
        store.delete_space(one.id, at).await,
        Err(StoreError::Invalid(_))
    ));
    assert!(matches!(
        store.delete_space_cascade(one.id, at).await,
        Err(StoreError::Invalid(_))
    ));
    assert!(store.space(one.id).await.unwrap().is_some());

    // Deleted with rows of its data on two backends: the id is being
    // released, still read, and given to nobody.
    let event = Event::new("space.deleted", T0).space(one.id);
    let rows = [data(one, Some("a")), data(one, Some("b"))];
    assert!(
        store
            .delete_space_leaving(one.id, at, &rows, &event)
            .await
            .unwrap()
    );
    assert_eq!(store.space(one.id).await.unwrap(), None);
    assert_eq!(store.container_uid(one.id).await.unwrap(), Some(FIRST));
    // Deleted with no row of its data given: the store writes one, on no
    // backend, as none is recorded for the space.
    let at = store.space(two.id).await.unwrap().unwrap().revision;
    let event = Event::new("space.deleted", T0).space(two.id);
    assert!(
        store
            .delete_space_leaving(two.id, at, &[], &event)
            .await
            .unwrap()
    );
    let written: Vec<_> = store
        .remains_of(two.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.kind == RemainKind::Data)
        .collect();
    assert_eq!(written.len(), 1, "{written:#?}");
    assert_eq!(written[0].backend, None);
    assert_eq!(
        store.container_uids().await.unwrap(),
        [
            StoredUid {
                space: one.id,
                uid: FIRST,
                releasing: true
            },
            StoredUid {
                space: two.id,
                uid: FIRST + 1,
                releasing: true
            },
        ]
    );
    // Nobody else gets them: the next space gets the one after.
    assert_eq!(alloc(three.id).await.unwrap(), Some(FIRST + 2));
    assert_eq!(alloc(four.id).await.unwrap(), None);
    // A deleted space is given nothing new.
    assert_eq!(alloc(one.id).await, Err(StoreError::NotFound));

    // The first row of its data deleted: a row is left, the id is kept.
    assert!(store.delete_remain(&rows[0]).await.unwrap());
    assert_eq!(store.container_uid(one.id).await.unwrap(), Some(FIRST));
    // A deletion that finds no row releases nothing.
    assert!(!store.delete_remain(&rows[0]).await.unwrap());
    assert_eq!(store.container_uid(one.id).await.unwrap(), Some(FIRST));
    // The last: released in the same step, free again, and the deleted
    // space is not known any more.
    assert!(store.delete_remain(&rows[1]).await.unwrap());
    assert_eq!(store.container_uid(one.id).await, Err(StoreError::NotFound));
    assert_eq!(alloc(four.id).await.unwrap(), Some(FIRST));
    assert_eq!(store.container_uid(two.id).await.unwrap(), Some(FIRST + 1));
    assert!(store.delete_remain(&written[0]).await.unwrap());
    assert_eq!(store.container_uid(two.id).await, Err(StoreError::NotFound));

    // A row of the data of a space that lives (a move's) ends, and the
    // space keeps its id in use.
    let left = data(three, Some("a"));
    assert!(store.insert_remain(&left).await.unwrap());
    assert!(store.delete_remain(&left).await.unwrap());
    assert_eq!(
        store.container_uid(three.id).await.unwrap(),
        Some(FIRST + 2)
    );

    // A space without an id is deleted as before.
    let five = space("five", &owner);
    store.insert_space(&five).await.unwrap();
    let at = store.space(five.id).await.unwrap().unwrap().revision;
    store.delete_space_cascade(five.id, at).await.unwrap();
    assert_eq!(
        store.container_uid(five.id).await,
        Err(StoreError::NotFound)
    );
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

/// One space allocated many times at once gets one id, and takes no
/// other (L8 of the review).
pub async fn one_space_allocated_at_once_gets_one_id<S: Store + Clone + 'static>(store: &S) {
    let owner = user("ada");
    store.insert_user(&owner).await.unwrap();
    let one = space("one", &owner);
    store.insert_space(&one).await.unwrap();
    let mut calls = Vec::new();
    for _ in 0..8 {
        let store = store.clone();
        calls.push(tokio::spawn(async move {
            store
                .allocate_container_uid(one.id, FIRST, LAST)
                .await
                .unwrap()
        }));
    }
    for call in calls {
        assert_eq!(call.await.unwrap(), Some(FIRST));
    }
    assert_eq!(store.container_uids().await.unwrap().len(), 1);
}

pub fn image(backend: &str, id: &str, name: &str) -> ImageRow {
    ImageRow {
        backend: backend.to_owned(),
        image_id: id.to_owned(),
        name: name.to_owned(),
        first_seen_at: T0,
        checked_at: T0,
        os: "ubuntu".to_owned(),
        os_version: "24.04".to_owned(),
        arch: "x86_64".to_owned(),
        interpreters: r#"{"python":[{"version":"3.12.3","path":"/usr/bin/python3.12"}]}"#
            .to_owned(),
        tools: r#"{"quarto":"/opt/quarto/bin/quarto"}"#.to_owned(),
        r_platform: None,
        state: StoredImageState::Usable,
        reason: None,
    }
}

/// Images recorded per backend, read back, recorded again (only the check
/// changes), and counted by the versions that need them.
pub async fn images_are_recorded_and_counted<S: Store>(store: &S) {
    let a = "a".repeat(64);
    let b = "b".repeat(64);
    assert_eq!(store.image("containers", &a).await.unwrap(), None);
    assert!(store.images("containers").await.unwrap().is_empty());
    let first = image("containers", &a, "default");
    store.record_image(&first).await.unwrap();
    assert_eq!(
        store.image("containers", &a).await.unwrap(),
        Some(first.clone())
    );
    let mut second = ImageRow {
        first_seen_at: T0 + 5,
        checked_at: T0 + 5,
        r_platform: Some("ubuntu-24.04".to_owned()),
        ..image("containers", &b, "with-r")
    };
    store.record_image(&second).await.unwrap();
    // The same id on another backend is a row of its own (C125(6)).
    let mut elsewhere = image("other", &a, "default");
    elsewhere.first_seen_at = T0 + 7;
    store.record_image(&elsewhere).await.unwrap();
    // Ordered by when first seen.
    assert_eq!(
        store.images("containers").await.unwrap(),
        [first.clone(), second.clone()]
    );
    assert_eq!(store.images("other").await.unwrap(), [elsewhere.clone()]);
    assert_eq!(store.image("other", &a).await.unwrap(), Some(elsewhere));
    assert_eq!(store.image("other", &b).await.unwrap(), None);

    // Recorded again: the first record stays, but for the check.
    let again = ImageRow {
        name: "renamed".to_owned(),
        first_seen_at: T0 + 50,
        checked_at: T0 + 50,
        interpreters: "{}".to_owned(),
        state: StoredImageState::Unusable,
        reason: Some("python3.12 reports 3.12.4".to_owned()),
        ..second.clone()
    };
    store.record_image(&again).await.unwrap();
    second.checked_at = T0 + 50;
    second.state = StoredImageState::Unusable;
    second.reason = Some("python3.12 reports 3.12.4".to_owned());
    assert_eq!(store.image("containers", &b).await.unwrap(), Some(second));

    // Counted by versions, by the spaces whose active version is on the
    // id, and by environments (C141(4)).
    let counted = |versions, active_spaces, environments| ImageUseCount {
        versions,
        active_spaces,
        environments,
    };
    assert_eq!(store.image_use(&a).await.unwrap(), counted(0, 0, 0));
    assert!(!store.versions_stored().await.unwrap());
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
    let mut made_versions = Vec::new();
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
        made_versions.push(stored);
    }
    assert!(store.versions_stored().await.unwrap());
    // No space has an active version yet.
    assert_eq!(store.image_use(&a).await.unwrap(), counted(3, 0, 0));
    assert_eq!(store.image_use(&b).await.unwrap(), counted(1, 0, 0));
    // `one` runs its third version (on `b`), `two` its first (on `a`).
    for (space, active) in [(&one, &made_versions[2]), (&two, &made_versions[3])] {
        let mut row = store.space(space.id).await.unwrap().unwrap();
        row.active_version_id = Some(active.id);
        store.update_space(&row).await.unwrap();
    }
    let mut built = environment("k-on-a");
    built.image_id = Some(a.clone());
    store.insert_environment(&built).await.unwrap();
    assert_eq!(store.image_use(&a).await.unwrap(), counted(3, 1, 1));
    assert_eq!(store.image_use(&b).await.unwrap(), counted(1, 1, 0));
    assert_eq!(store.image_use("unknown").await.unwrap(), counted(0, 0, 0));
}

/// A row goes once its image is gone from the host and nothing refers to
/// it; rows of another backend, rows still on the host and rows a version
/// or an environment needs stay (C125(6)).
pub async fn images_gone_and_unused_are_forgotten<S: Store>(store: &S) {
    let id = |c: char| c.to_string().repeat(64);
    for (backend, c) in [
        ("containers", 'a'),
        ("containers", 'b'),
        ("containers", 'c'),
        ("containers", 'd'),
        ("containers", 'e'),
        ("other", 'a'),
    ] {
        store
            .record_image(&image(backend, &id(c), "x"))
            .await
            .unwrap();
    }
    // `b` is a version's, `c` an environment's, `d` still on the host.
    let owner = user("ada");
    store.insert_user(&owner).await.unwrap();
    let one = space("one", &owner);
    store.insert_space(&one).await.unwrap();
    let files = bundle(&one, "one");
    store.insert_bundle(&files).await.unwrap();
    let mut on_b = version(&files);
    on_b.image_id = Some(id('b'));
    store.insert_version(&on_b).await.unwrap();
    let mut built = environment("k-on-c");
    built.image_id = Some(id('c'));
    store.insert_environment(&built).await.unwrap();
    assert_eq!(
        store.environment(built.id).await.unwrap().unwrap().image_id,
        Some(id('c'))
    );
    // The ids the kinds keep (piece 4.3-I): a version's and an
    // environment's, once each.
    let mut twice = version(&files);
    twice.image_id = Some(id('b'));
    store.insert_version(&twice).await.unwrap();
    assert_eq!(store.images_needed().await.unwrap(), [id('b'), id('c')]);

    let gone = store.forget_images("containers", &[id('d')]).await.unwrap();
    assert_eq!(gone, 2);
    let left: Vec<String> = store
        .images("containers")
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.image_id)
        .collect();
    assert_eq!(left, [id('b'), id('c'), id('d')]);
    assert_eq!(store.images("other").await.unwrap().len(), 1);
    // Again: nothing more goes.
    assert_eq!(
        store.forget_images("containers", &[id('d')]).await.unwrap(),
        0
    );
    // An entry that left the configuration: every row nothing refers to.
    assert_eq!(store.forget_images("other", &[]).await.unwrap(), 1);
    assert!(store.images("other").await.unwrap().is_empty());
}
