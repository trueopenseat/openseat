//! A space's notification and its outbox (webhooks, W1; design
//! `webhooks.md`, C12, C15, C29, C30).

use super::{T0, space, user};
use crate::model::{
    NotifyCaps, NotifyEnqueued, NotifySealed, NotifyWait, Space, SpaceNotify, User,
};
use crate::repo::{Store, StoreError};
use openseat_types::api::hooks::{NotifyCap, NotifyOn, NotifySuspended};
use openseat_types::id::DeliveryId;

/// A notification of `space`, as it is first set by its owner.
pub fn notify_of(space: &Space, by: &User) -> SpaceNotify {
    SpaceNotify {
        space_id: space.id,
        created_at: T0,
        updated_at: T0,
        revision: 0,
        host: "hooks.example.com".to_owned(),
        url_key_id: "k1".to_owned(),
        url_ciphertext: vec![1, 2, 3],
        secret_key_id: "k1".to_owned(),
        secret_ciphertext: vec![4, 5, 6],
        on: NotifyOn::Failure,
        set_by: Some(by.id),
        owner_id: space.owner_id,
        suspended: None,
        failures: 0,
        next_attempt_at: 0,
        dead: false,
        delivered_once: false,
        last_outcome: None,
        last_outcome_at: None,
        given_up: 0,
        dropped: 0,
        told_hour: 0,
    }
}

/// A space and its notification, stored.
async fn notified<S: Store>(store: &S, name: &str, owner: &User) -> (Space, SpaceNotify) {
    let space = space(name, owner);
    store.insert_space(&space).await.unwrap();
    let put = store
        .put_notify(&notify_of(&space, owner), 0, NotifyWait::Keep)
        .await
        .unwrap();
    (space, put)
}

const CAPS: NotifyCaps = NotifyCaps {
    space: 3,
    dead_space: 1,
    owner: 5,
    hub: 7,
};

pub async fn a_notification_is_set_and_cleared<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let report = space("report", &ada);
    store.insert_space(&report).await.unwrap();
    assert_eq!(store.notify(report.id).await.unwrap(), None);

    // A first write expects no row; the revision starts at 1.
    let put = store
        .put_notify(&notify_of(&report, &ada), 0, NotifyWait::Keep)
        .await
        .unwrap();
    assert_eq!(put.revision, 1);
    assert_eq!(store.notify(report.id).await.unwrap(), Some(put.clone()));
    // The same write again, as if it was the first, is a conflict.
    assert_eq!(
        store
            .put_notify(&notify_of(&report, &ada), 0, NotifyWait::Keep)
            .await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .put_notify(&notify_of(&report, &ada), 5, NotifyWait::Keep)
            .await,
        Err(StoreError::Conflict)
    );
    // A space that is not there.
    let missing = space("missing", &ada);
    assert_eq!(
        store
            .put_notify(&notify_of(&missing, &ada), 0, NotifyWait::Keep)
            .await,
        Err(StoreError::NotFound)
    );

    // A change keeps the wait as it was, or starts it over.
    let row = store
        .enqueue_notify(report.id, "run.ended", "{}", T0 + 1, &NotifyCaps::STANDARD)
        .await
        .unwrap();
    assert!(row.written);
    let id = store.notify_rows(report.id).await.unwrap()[0].id;
    store
        .notify_retry(report.id, 1, id, T0 + 500, "timeout", T0 + 2)
        .await
        .unwrap();
    store
        .notify_give_up(report.id, 1, id, T0 + 900, "gone", T0 + 3)
        .await
        .unwrap();
    let waiting = store.notify(report.id).await.unwrap().unwrap();
    assert!(waiting.dead && waiting.failures == 2 && !waiting.delivered_once);
    let mut changed = notify_of(&report, &ada);
    changed.host = "other.example.com".to_owned();
    changed.on = NotifyOn::Always;
    changed.updated_at = T0 + 10;
    let kept = store
        .put_notify(&changed, 1, NotifyWait::Keep)
        .await
        .unwrap();
    assert_eq!(kept.revision, 2);
    assert_eq!(kept.host, "other.example.com");
    assert_eq!(kept.on, NotifyOn::Always);
    assert_eq!(kept.created_at, T0);
    assert_eq!(kept.updated_at, T0 + 10);
    assert_eq!(
        (kept.failures, kept.dead, kept.delivered_once, kept.given_up),
        (2, true, false, 1)
    );
    let reset = store
        .put_notify(&changed, 2, NotifyWait::Reset)
        .await
        .unwrap();
    assert_eq!(reset.revision, 3);
    assert_eq!(
        (
            reset.failures,
            reset.next_attempt_at,
            reset.dead,
            reset.delivered_once,
            reset.given_up
        ),
        (0, 0, false, false, 1),
        "the counts of rows given up stay"
    );

    // Clearing at the wrong revision is a conflict; nothing goes.
    store
        .enqueue_notify(report.id, "run.ended", "{}", T0 + 20, &NotifyCaps::STANDARD)
        .await
        .unwrap();
    assert_eq!(
        store.clear_notify(report.id, Some(1)).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(store.notify_rows(report.id).await.unwrap().len(), 1);
    // Clearing takes the waiting rows with it, once.
    assert!(store.clear_notify(report.id, Some(3)).await.unwrap());
    assert_eq!(store.notify(report.id).await.unwrap(), None);
    assert!(store.notify_rows(report.id).await.unwrap().is_empty());
    assert!(!store.clear_notify(report.id, None).await.unwrap());
    // Without a notification nothing is written.
    assert_eq!(
        store
            .enqueue_notify(report.id, "run.ended", "{}", T0, &NotifyCaps::STANDARD)
            .await
            .unwrap(),
        NotifyEnqueued::default()
    );
}

pub async fn the_outbox_keeps_its_caps<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let bob = user("bob");
    store.insert_user(&bob).await.unwrap();
    let (a1, _) = notified(store, "a1", &ada).await;
    let (a2, _) = notified(store, "a2", &ada).await;
    let (b1, _) = notified(store, "b1", &bob).await;
    let (b2, _) = notified(store, "b2", &bob).await;

    // The space's cap: the oldest row goes, and is counted on the space.
    let mut at = T0;
    let mut write = |space: &Space| {
        at += 1;
        (space.id, at)
    };
    for n in 0..3 {
        let (id, now) = write(&a1);
        let out = store
            .enqueue_notify(id, "run.ended", &format!("{n}"), now, &CAPS)
            .await
            .unwrap();
        assert!(out.written && out.dropped.is_empty());
    }
    let (id, now) = write(&a1);
    let out = store
        .enqueue_notify(id, "run.ended", "3", now, &CAPS)
        .await
        .unwrap();
    assert_eq!(out.dropped, [(a1.id, NotifyCap::Space)]);
    let payloads: Vec<String> = store
        .notify_rows(a1.id)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.payload)
        .collect();
    assert_eq!(payloads, ["1", "2", "3"], "oldest first");
    assert_eq!(store.notify(a1.id).await.unwrap().unwrap().dropped, 1);

    // The owner's cap: 3 rows of a1 and 2 more of a2 make 5; the next row
    // of either drops the oldest of the owner's fullest space.
    for n in 0..2 {
        let (id, now) = write(&a2);
        let out = store
            .enqueue_notify(id, "run.ended", &format!("x{n}"), now, &CAPS)
            .await
            .unwrap();
        assert!(out.dropped.is_empty());
    }
    let (id, now) = write(&a2);
    let out = store
        .enqueue_notify(id, "run.ended", "x2", now, &CAPS)
        .await
        .unwrap();
    assert_eq!(out.dropped, [(a1.id, NotifyCap::Owner)]);
    assert_eq!(store.notify_rows(a1.id).await.unwrap().len(), 2);
    assert_eq!(store.notify_rows(a2.id).await.unwrap().len(), 3);
    assert_eq!(store.notify(a1.id).await.unwrap().unwrap().dropped, 2);

    // The Hub's cap: 5 rows of ada's and 2 of bob's are 7.
    for n in 0..2 {
        let (id, now) = write(&b1);
        let out = store
            .enqueue_notify(id, "run.ended", &format!("y{n}"), now, &CAPS)
            .await
            .unwrap();
        assert!(out.dropped.is_empty(), "{n}");
    }
    let (id, now) = write(&b2);
    let out = store
        .enqueue_notify(id, "run.ended", "z", now, &CAPS)
        .await
        .unwrap();
    assert_eq!(out.dropped.len(), 1);
    assert_eq!(out.dropped[0].1, NotifyCap::Hub);
    assert_eq!(out.dropped[0].0, a2.id, "the space with the most rows");
    assert_eq!(store.notify(a2.id).await.unwrap().unwrap().dropped, 1);

    // A dead space holds fewer rows: its next row replaces the one it has.
    let (c, _) = notified(store, "c", &bob).await;
    let one = store
        .enqueue_notify(c.id, "run.ended", "first", T0 + 100, &NotifyCaps::STANDARD)
        .await
        .unwrap();
    assert!(one.written);
    let row = store.notify_rows(c.id).await.unwrap()[0].id;
    store
        .notify_give_up(c.id, 1, row, T0 + 200, "gone", T0 + 101)
        .await
        .unwrap();
    assert!(store.notify(c.id).await.unwrap().unwrap().dead);
    let caps = NotifyCaps {
        space: 3,
        dead_space: 1,
        ..NotifyCaps::STANDARD
    };
    for n in 0..2 {
        let out = store
            .enqueue_notify(c.id, "run.ended", &format!("d{n}"), T0 + 110 + n, &caps)
            .await
            .unwrap();
        assert_eq!(
            out.dropped.len(),
            usize::from(n == 1),
            "{n}: one row fits a dead space"
        );
        if n == 1 {
            assert_eq!(out.dropped, [(c.id, NotifyCap::DeadSpace)]);
        }
    }
    assert_eq!(store.notify_rows(c.id).await.unwrap().len(), 1);
}

pub async fn rows_are_delivered_retried_and_given_up<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let (a, _) = notified(store, "a", &ada).await;
    let (b, _) = notified(store, "b", &ada).await;
    let caps = NotifyCaps::STANDARD;
    for (space, at) in [(&a, T0 + 1), (&a, T0 + 2), (&b, T0 + 3)] {
        store
            .enqueue_notify(space.id, "run.ended", "{}", at, &caps)
            .await
            .unwrap();
    }
    // Every space with a row is due, the ones waiting longest first.
    let due = store.due_notify_spaces(T0 + 10, 10).await.unwrap();
    assert_eq!(due.iter().map(|d| d.space_id).collect::<Vec<_>>().len(), 2);
    assert!(due.iter().all(|d| !d.delivered_once && d.failures == 0));
    assert_eq!(store.due_notify_spaces(T0 + 10, 1).await.unwrap().len(), 1);

    // A retry makes the space wait, by space and not by row.
    let rows = store.notify_rows(a.id).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows[0].created_at <= rows[1].created_at);
    store
        .notify_retry(a.id, 1, rows[0].id, T0 + 60_000, "timeout", T0 + 11)
        .await
        .unwrap();
    let waiting = store.notify(a.id).await.unwrap().unwrap();
    assert_eq!(
        (waiting.failures, waiting.next_attempt_at),
        (1, T0 + 60_000)
    );
    assert_eq!(waiting.last_outcome.as_deref(), Some("timeout"));
    assert_eq!(waiting.last_outcome_at, Some(T0 + 11));
    assert_eq!(store.notify_rows(a.id).await.unwrap()[0].attempts, 1);
    let due = store.due_notify_spaces(T0 + 20, 10).await.unwrap();
    assert_eq!(due.iter().map(|d| d.space_id).collect::<Vec<_>>(), [b.id]);
    let due = store.due_notify_spaces(T0 + 60_000, 10).await.unwrap();
    assert_eq!(due.len(), 2);

    // A delivery deletes its row, once, and proves the space.
    assert!(
        store
            .notify_delivered(a.id, 1, rows[0].id, "200", T0 + 12)
            .await
            .unwrap()
    );
    assert!(
        !store
            .notify_delivered(a.id, 1, rows[0].id, "200", T0 + 13)
            .await
            .unwrap()
    );
    let proven = store.notify(a.id).await.unwrap().unwrap();
    assert!(proven.delivered_once && !proven.dead);
    assert_eq!((proven.failures, proven.next_attempt_at), (0, 0));
    assert_eq!(store.notify_rows(a.id).await.unwrap().len(), 1);
    let due = store.due_notify_spaces(T0 + 20, 10).await.unwrap();
    assert!(due.iter().any(|d| d.space_id == a.id && d.delivered_once));

    // A row given up is deleted, counted, and the space is dead; a row of
    // another space is not touched by it.
    let last = store.notify_rows(a.id).await.unwrap()[0].id;
    assert!(
        !store
            .notify_give_up(b.id, 1, last, T0 + 5, "gone", T0 + 14)
            .await
            .unwrap()
    );
    assert!(
        store
            .notify_give_up(a.id, 1, last, T0 + 90_000, "gone", T0 + 15)
            .await
            .unwrap()
    );
    let dead = store.notify(a.id).await.unwrap().unwrap();
    assert!(dead.dead);
    assert_eq!(dead.given_up, 1);
    assert_eq!(dead.next_attempt_at, T0 + 90_000);
    assert!(store.notify_rows(a.id).await.unwrap().is_empty());
    // No row, no call: a space without rows is not due.
    assert!(
        !store
            .due_notify_spaces(T0 + 1_000_000, 10)
            .await
            .unwrap()
            .iter()
            .any(|d| d.space_id == a.id)
    );

    // Rows that waited too long are given up together, per space.
    store
        .enqueue_notify(a.id, "run.ended", "old", T0 + 100, &caps)
        .await
        .unwrap();
    store
        .enqueue_notify(a.id, "run.ended", "new", T0 + 5_000, &caps)
        .await
        .unwrap();
    let gone = store
        .give_up_old_notify_rows(T0 + 100, "expired", T0 + 6_000)
        .await
        .unwrap();
    // `b` holds a row of T0 + 3, which is older.
    let mut gone = gone;
    gone.sort_by_key(|(space, _)| space.to_string());
    let mut want = vec![(a.id, 1), (b.id, 1)];
    want.sort_by_key(|(space, _)| space.to_string());
    assert_eq!(gone, want);
    let a_now = store.notify(a.id).await.unwrap().unwrap();
    assert_eq!(a_now.given_up, 2);
    assert!(a_now.dead);
    assert_eq!(a_now.last_outcome.as_deref(), Some("expired"));
    assert_eq!(store.notify_rows(a.id).await.unwrap().len(), 1);
    assert!(store.notify_rows(b.id).await.unwrap().is_empty());
    assert!(
        store
            .give_up_old_notify_rows(T0, "expired", T0 + 7_000)
            .await
            .unwrap()
            .is_empty()
    );
}

pub async fn a_change_of_owner_suspends_the_notification<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let bob = user("bob");
    store.insert_user(&bob).await.unwrap();
    let (a, put) = notified(store, "a", &ada).await;
    let (quiet, _) = notified(store, "quiet", &ada).await;
    store
        .enqueue_notify(a.id, "run.ended", "{}", T0 + 1, &NotifyCaps::STANDARD)
        .await
        .unwrap();
    // A change that is not of the owner leaves it as it is.
    let mut retitled = store.space(a.id).await.unwrap().unwrap();
    retitled.title = Some("Report".to_owned());
    retitled.updated_at = T0 + 2;
    let retitled = store.update_space(&retitled).await.unwrap();
    assert_eq!(store.notify(a.id).await.unwrap().unwrap(), put);
    assert_eq!(store.notify_rows(a.id).await.unwrap().len(), 1);

    // A change of owner suspends it and deletes the rows, in the same write.
    let mut moved = retitled.clone();
    moved.owner_id = bob.id;
    moved.updated_at = T0 + 3;
    store.update_space(&moved).await.unwrap();
    let suspended = store.notify(a.id).await.unwrap().unwrap();
    assert_eq!(suspended.suspended, Some(NotifySuspended::OwnerChanged));
    assert_eq!(suspended.revision, put.revision + 1);
    assert_eq!(suspended.owner_id, ada.id, "the owner it was set under");
    assert!(store.notify_rows(a.id).await.unwrap().is_empty());
    // A suspended notification takes no rows and is never due.
    let out = store
        .enqueue_notify(a.id, "run.ended", "{}", T0 + 4, &NotifyCaps::STANDARD)
        .await
        .unwrap();
    assert!(!out.written);
    assert!(
        !store
            .due_notify_spaces(T0 + 10_000, 10)
            .await
            .unwrap()
            .iter()
            .any(|d| d.space_id == a.id)
    );
    // Another space of the same owner is not touched.
    assert_eq!(
        store.notify(quiet.id).await.unwrap().unwrap().suspended,
        None
    );

    // Set again by the new owner, it is as new.
    let mut again = notify_of(&moved, &bob);
    again.updated_at = T0 + 5;
    let lifted = store
        .put_notify(&again, suspended.revision, NotifyWait::Reset)
        .await
        .unwrap();
    assert_eq!(lifted.suspended, None);
    assert_eq!(lifted.owner_id, bob.id);
}

pub async fn the_rows_of_a_space_go_with_it<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let (a, _) = notified(store, "a", &ada).await;
    store
        .enqueue_notify(a.id, "run.ended", "{}", T0 + 1, &NotifyCaps::STANDARD)
        .await
        .unwrap();
    let hook = super::hooks::run_hook(a.id, &ada, "run", "h1");
    store.insert_hook(&hook, 10).await.unwrap();
    let git = super::hooks::git_hook(a.id, &ada, "push");
    store.insert_hook(&git, 10).await.unwrap();
    let (b, _) = notified(store, "b", &ada).await;
    store
        .enqueue_notify(b.id, "run.ended", "{}", T0 + 1, &NotifyCaps::STANDARD)
        .await
        .unwrap();
    let b_hook = super::hooks::run_hook(b.id, &ada, "run", "h2");
    store.insert_hook(&b_hook, 10).await.unwrap();

    let stored = store.space(a.id).await.unwrap().unwrap();
    store
        .delete_space_cascade(stored.id, stored.revision)
        .await
        .unwrap();
    assert_eq!(store.notify(a.id).await.unwrap(), None);
    assert!(store.notify_rows(a.id).await.unwrap().is_empty());
    assert!(store.hooks_of_space(a.id).await.unwrap().is_empty());
    assert_eq!(store.hook(hook.id).await.unwrap(), None);
    // The other space has its own.
    assert_eq!(store.notify_rows(b.id).await.unwrap().len(), 1);
    assert_eq!(store.hook(b_hook.id).await.unwrap(), Some(b_hook));

    // Deleted without the cascade, a space with these goes as well.
    let stored = store.space(b.id).await.unwrap().unwrap();
    store
        .delete_space(stored.id, stored.revision)
        .await
        .unwrap();
    assert_eq!(store.notify(b.id).await.unwrap(), None);
    assert!(store.notify_rows(b.id).await.unwrap().is_empty());
}

pub async fn sealed_values_are_sealed_again<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let (a, put) = notified(store, "a", &ada).await;
    let (_b, _) = notified(store, "b", &ada).await;
    assert_eq!(store.sealed_notifications().await.unwrap().len(), 2);

    assert!(
        store
            .reseal_notify(a.id, NotifySealed::Address, "k1", "k2", &[9, 9])
            .await
            .unwrap()
    );
    assert!(
        !store
            .reseal_notify(a.id, NotifySealed::Address, "k1", "k3", &[8])
            .await
            .unwrap()
    );
    let after = store.notify(a.id).await.unwrap().unwrap();
    assert_eq!(after.url_key_id, "k2");
    assert_eq!(after.url_ciphertext, vec![9, 9]);
    assert_eq!(after.secret_key_id, "k1", "the secret is as it was");
    // Nothing else of the row changes, its revision least.
    assert_eq!(after.revision, put.revision);
    assert_eq!(after.updated_at, put.updated_at);
    assert!(
        store
            .reseal_notify(a.id, NotifySealed::Secret, "k1", "k2", &[7])
            .await
            .unwrap()
    );
    let after = store.notify(a.id).await.unwrap().unwrap();
    assert_eq!(after.secret_key_id, "k2");
    assert_eq!(after.secret_ciphertext, vec![7]);
    assert!(
        !store
            .reseal_notify(
                openseat_types::id::SpaceId::new(),
                NotifySealed::Secret,
                "k1",
                "k2",
                &[1]
            )
            .await
            .unwrap()
    );
    let _ = DeliveryId::new();
}

pub async fn a_late_record_does_not_touch_a_new_receiver<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let (a, put) = notified(store, "a", &ada).await;
    store
        .enqueue_notify(a.id, "run.ended", "{}", T0 + 1, &NotifyCaps::STANDARD)
        .await
        .unwrap();
    let row = store.notify_rows(a.id).await.unwrap()[0].id;
    // The receiver is changed after the sender read the row at `put`.
    let mut changed = notify_of(&a, &ada);
    changed.host = "new.example.com".to_owned();
    let new = store
        .put_notify(&changed, put.revision, NotifyWait::Reset)
        .await
        .unwrap();
    let old = put.revision;
    assert!(
        !store
            .notify_give_up(a.id, old, row, T0 + 100, "gone", T0 + 2)
            .await
            .unwrap()
    );
    assert!(
        !store
            .notify_retry(a.id, old, row, T0 + 100, "timeout", T0 + 3)
            .await
            .unwrap()
    );
    assert!(
        !store
            .notify_delivered(a.id, old, row, "200", T0 + 4)
            .await
            .unwrap()
    );
    let after = store.notify(a.id).await.unwrap().unwrap();
    assert_eq!(after, new, "nothing of the new receiver was written");
    let rows = store.notify_rows(a.id).await.unwrap();
    assert_eq!((rows.len(), rows[0].attempts), (1, 0));
    // At the revision it has, the records are written.
    assert!(
        store
            .notify_retry(a.id, new.revision, row, T0 + 100, "timeout", T0 + 5)
            .await
            .unwrap()
    );
    assert_eq!(store.notify(a.id).await.unwrap().unwrap().failures, 1);
}

pub async fn a_notification_is_written_for_the_spaces_owner<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let bob = user("bob");
    store.insert_user(&bob).await.unwrap();
    let report = space("report", &ada);
    store.insert_space(&report).await.unwrap();
    // The first write was made for the owner the space had; the space was
    // given to bob meanwhile.
    let for_ada = notify_of(&report, &ada);
    let mut moved = store.space(report.id).await.unwrap().unwrap();
    moved.owner_id = bob.id;
    moved.updated_at = T0 + 1;
    store.update_space(&moved).await.unwrap();
    assert_eq!(
        store.put_notify(&for_ada, 0, NotifyWait::Keep).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(store.notify(report.id).await.unwrap(), None);
    let for_bob = notify_of(&moved, &bob);
    store
        .put_notify(&for_bob, 0, NotifyWait::Keep)
        .await
        .unwrap();
    // An update for another owner is refused too.
    assert_eq!(
        store.put_notify(&for_ada, 1, NotifyWait::Keep).await,
        Err(StoreError::Conflict)
    );
}

pub async fn an_activation_that_changes_the_owner_suspends_the_notification<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let bob = user("bob");
    store.insert_user(&bob).await.unwrap();
    let (a, put) = notified(store, "a", &ada).await;
    store
        .enqueue_notify(a.id, "run.ended", "{}", T0 + 1, &NotifyCaps::STANDARD)
        .await
        .unwrap();
    let mut moved = store.space(a.id).await.unwrap().unwrap();
    moved.owner_id = bob.id;
    moved.updated_at = T0 + 2;
    store.activate_job_version(&moved, None).await.unwrap();
    let after = store.notify(a.id).await.unwrap().unwrap();
    assert_eq!(after.suspended, Some(NotifySuspended::OwnerChanged));
    assert_eq!(after.revision, put.revision + 1);
    assert!(store.notify_rows(a.id).await.unwrap().is_empty());
}
