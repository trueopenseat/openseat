//! A space's notification and its outbox (webhooks, W1; design
//! `webhooks.md`, C12, C15, C29, C30).

use super::{T0, space, user};
use crate::model::{
    NotifyCaps, NotifyEnqueued, NotifySealed, NotifyWait, Owner, Space, SpaceNotify, User,
};
use crate::repo::{Store, StoreError};
use openseat_types::api::hooks::{NotifyCap, NotifyOn, NotifySuspended};
use openseat_types::id::{DeliveryId, GalaxyId, SpaceId};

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
        owner: space.owner,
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
    // An owner that is no account is not stored by this release.
    let mut elsewhere = notify_of(&report, &ada);
    elsewhere.owner = Owner::Unknown;
    assert!(matches!(
        store.put_notify(&elsewhere, 0, NotifyWait::Keep).await,
        Err(StoreError::Invalid(_))
    ));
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
    let made = store.notify(report.id).await.unwrap().unwrap().created_at;
    assert_eq!(
        store.clear_notify(report.id, Some((1, made))).await,
        Err(StoreError::Conflict)
    );
    // The right revision of another notification (one set after a clear
    // starts again at 1, and may be at 3 again) is a conflict too.
    assert_eq!(
        store.clear_notify(report.id, Some((3, made + 1))).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(store.notify_rows(report.id).await.unwrap().len(), 1);
    // Clearing takes the waiting rows with it, once.
    assert!(
        store
            .clear_notify(report.id, Some((3, made)))
            .await
            .unwrap()
    );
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
    let due = store.due_notify_spaces(T0 + 10, None, 10).await.unwrap();
    assert_eq!(due.iter().map(|d| d.space_id).collect::<Vec<_>>().len(), 2);
    assert!(due.iter().all(|d| !d.delivered_once && d.failures == 0));
    assert_eq!(
        store
            .due_notify_spaces(T0 + 10, None, 1)
            .await
            .unwrap()
            .len(),
        1
    );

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
    let due = store.due_notify_spaces(T0 + 20, None, 10).await.unwrap();
    assert_eq!(due.iter().map(|d| d.space_id).collect::<Vec<_>>(), [b.id]);
    let due = store
        .due_notify_spaces(T0 + 60_000, None, 10)
        .await
        .unwrap();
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
    let due = store.due_notify_spaces(T0 + 20, None, 10).await.unwrap();
    assert!(due.iter().any(|d| d.space_id == a.id && d.delivered_once));
    // The two lanes are taken apart, each by the age of its oldest waiting
    // row (`a` waits since T0 + 2, `b` since T0 + 3), and each limited alone.
    use crate::model::NotifyLane;
    let ids =
        |due: Vec<crate::model::DueNotify>| due.iter().map(|d| d.space_id).collect::<Vec<_>>();
    assert_eq!(
        ids(store.due_notify_spaces(T0 + 20, None, 10).await.unwrap()),
        [a.id, b.id]
    );
    assert_eq!(
        ids(store
            .due_notify_spaces(T0 + 20, Some(NotifyLane::Proven), 10)
            .await
            .unwrap()),
        [a.id]
    );
    assert_eq!(
        ids(store
            .due_notify_spaces(T0 + 20, Some(NotifyLane::Failing), 10)
            .await
            .unwrap()),
        [b.id]
    );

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
            .due_notify_spaces(T0 + 1_000_000, None, 10)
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
    moved.owner = Owner::User(bob.id);
    moved.updated_at = T0 + 3;
    store.update_space(&moved).await.unwrap();
    let suspended = store.notify(a.id).await.unwrap().unwrap();
    assert_eq!(suspended.suspended, Some(NotifySuspended::OwnerChanged));
    assert_eq!(suspended.revision, put.revision + 1);
    assert_eq!(
        suspended.owner,
        Owner::User(ada.id),
        "the owner it was set under"
    );
    assert!(store.notify_rows(a.id).await.unwrap().is_empty());
    // A suspended notification takes no rows and is never due.
    let out = store
        .enqueue_notify(a.id, "run.ended", "{}", T0 + 4, &NotifyCaps::STANDARD)
        .await
        .unwrap();
    assert!(!out.written);
    assert!(
        !store
            .due_notify_spaces(T0 + 10_000, None, 10)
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
    assert_eq!(lifted.owner, Owner::User(bob.id));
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
    moved.owner = Owner::User(bob.id);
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
    moved.owner = Owner::User(bob.id);
    moved.updated_at = T0 + 2;
    store.activate_job_version(&moved, None).await.unwrap();
    let after = store.notify(a.id).await.unwrap().unwrap();
    assert_eq!(after.suspended, Some(NotifySuspended::OwnerChanged));
    assert_eq!(after.revision, put.revision + 1);
    assert!(store.notify_rows(a.id).await.unwrap().is_empty());
}

// ---- W4: the rows an end writes (C14, C15), the test row, the hourly marks ----

use super::runs::run;
use super::schedules::stored_version;
use super::{bundle, deployment};
use crate::model::{DeploymentState, EndWrites, NotifyFacts, NotifyTold};
use openseat_types::api::hooks::{NotifyBody, NotifyEvent};
use openseat_types::api::runs::RunState;
use openseat_types::error::ErrorCode;

pub(super) fn facts(caps: NotifyCaps) -> NotifyFacts {
    NotifyFacts {
        hub: "hub.example.com".to_owned(),
        space_name: "report".to_owned(),
        space_url: "https://report.apps.example.com/".to_owned(),
        caps,
    }
}

fn notifying(caps: NotifyCaps) -> EndWrites {
    EndWrites {
        unit: None,
        mail: None,
        retry: None,
        notify: Some(facts(caps)),
    }
}

fn run_ended(mut run: crate::model::Run, state: RunState, at: i64) -> crate::model::Run {
    run.state = state;
    run.started_at = Some(at - 5);
    run.finished_at = Some(at);
    run.updated_at = at;
    run.reason = match state {
        RunState::Failed => Some(ErrorCode::RunFailed),
        RunState::TimedOut => Some(ErrorCode::RunTimedOut),
        RunState::Cancelled => Some(ErrorCode::RunCancelled),
        _ => None,
    };
    run
}

fn body_of(row: &crate::model::NotifyRow) -> NotifyBody {
    serde_json::from_str(&row.payload).expect("a stored body is a notification body")
}

pub async fn a_run_s_end_writes_its_notification_row<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let report = space("report", &ada);
    store.insert_space(&report).await.unwrap();
    let version = stored_version(store, &report).await;
    let caps = NotifyCaps::STANDARD;

    // No notification: the end is written and no row.
    let first = run(&version, &ada);
    store.insert_run(&first).await.unwrap();
    store
        .end_run(
            &run_ended(first, RunState::Failed, T0 + 10),
            RunState::Queued,
            &notifying(caps),
        )
        .await
        .unwrap();
    assert!(store.notify_rows(report.id).await.unwrap().is_empty());

    let set = store
        .put_notify(&notify_of(&report, &ada), 0, NotifyWait::Keep)
        .await
        .unwrap();

    // A failure writes one row, with the body of §4: codes, ids, times; the
    // row's id is the delivery id.
    let mut failing = run(&version, &ada);
    failing.message = Some("MARKER-message".to_owned());
    failing.variant = String::new();
    failing.params = Some(
        serde_json::json!({"MARKER-name": "MARKER-value"})
            .as_object()
            .unwrap()
            .clone(),
    );
    store.insert_run(&failing).await.unwrap();
    let ended = store
        .end_run(
            &run_ended(failing.clone(), RunState::Failed, T0 + 20),
            RunState::Queued,
            &notifying(caps),
        )
        .await
        .unwrap();
    assert!(ended.notify_dropped.is_empty());
    let rows = store.notify_rows(report.id).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].event, "run.ended");
    assert_eq!(rows[0].created_at, T0 + 20);
    assert!(!rows[0].payload.contains("MARKER"), "{}", rows[0].payload);
    let body = body_of(&rows[0]);
    assert_eq!(body.event, NotifyEvent::RunEnded);
    assert_eq!(body.delivery, rows[0].id.to_string());
    assert_eq!(body.hub, "hub.example.com");
    assert_eq!(body.space.id, report.id);
    assert_eq!(body.space.name, "report");
    assert_eq!(body.space.url, "https://report.apps.example.com/");
    assert_eq!(body.occurred_at.as_millis(), T0 + 20);
    assert!(body.deployment.is_none());
    let shown = body.run.unwrap();
    assert_eq!(shown.id, failing.id.to_string());
    assert_eq!(shown.state, "failed");
    assert_eq!(shown.reason.as_deref(), Some("run.failed"));
    assert_eq!(shown.trigger, "api");
    assert_eq!(shown.attempt, 1);
    assert_eq!(shown.version, u32::try_from(version.number).ok());
    assert_eq!(shown.variant, None);
    assert_eq!(shown.started_at.map(|t| t.as_millis()), Some(T0 + 15));
    assert_eq!(shown.finished_at.map(|t| t.as_millis()), Some(T0 + 20));

    // `failure` writes nothing for a success; `always` does.
    let ok = run(&version, &ada);
    store.insert_run(&ok).await.unwrap();
    store
        .end_run(
            &run_ended(ok, RunState::Succeeded, T0 + 30),
            RunState::Queued,
            &notifying(caps),
        )
        .await
        .unwrap();
    assert_eq!(store.notify_rows(report.id).await.unwrap().len(), 1);
    let mut always = notify_of(&report, &ada);
    always.on = NotifyOn::Always;
    always.updated_at = T0 + 31;
    store
        .put_notify(&always, set.revision, NotifyWait::Keep)
        .await
        .unwrap();
    let ok = run(&version, &ada);
    store.insert_run(&ok).await.unwrap();
    store
        .end_run(
            &run_ended(ok.clone(), RunState::Succeeded, T0 + 32),
            RunState::Queued,
            &notifying(caps),
        )
        .await
        .unwrap();
    let rows = store.notify_rows(report.id).await.unwrap();
    assert_eq!(rows.len(), 2);
    let shown = body_of(&rows[1]).run.unwrap();
    assert_eq!((shown.state.as_str(), shown.reason), ("succeeded", None));

    // A cancelled run writes nothing, even for `always`; and neither does a
    // run that will be tried again, nor an end whose caller did not ask.
    let cancelled = run(&version, &ada);
    store.insert_run(&cancelled).await.unwrap();
    store
        .end_run(
            &run_ended(cancelled, RunState::Cancelled, T0 + 40),
            RunState::Queued,
            &notifying(caps),
        )
        .await
        .unwrap();
    let first_try = run(&version, &ada);
    store.insert_run(&first_try).await.unwrap();
    let mut retry = run(&version, &ada);
    retry.retry_of = Some(first_try.id);
    retry.attempt = 2;
    let tried = store
        .end_run(
            &run_ended(first_try, RunState::Failed, T0 + 41),
            RunState::Queued,
            &EndWrites {
                unit: None,
                mail: None,
                retry: Some(retry.clone()),
                notify: Some(facts(caps)),
            },
        )
        .await
        .unwrap();
    assert_eq!(tried.retry.as_ref().map(|r| r.id), Some(retry.id));
    let unasked = run(&version, &ada);
    store.insert_run(&unasked).await.unwrap();
    store
        .end_run(
            &run_ended(unasked, RunState::Failed, T0 + 42),
            RunState::Queued,
            &EndWrites::default(),
        )
        .await
        .unwrap();
    assert_eq!(store.notify_rows(report.id).await.unwrap().len(), 2);

    // The last attempt of a retried run does write one, and names its
    // attempt and its trigger.
    let last = retry.clone();
    store
        .end_run(
            &run_ended(last, RunState::TimedOut, T0 + 50),
            RunState::Queued,
            &notifying(caps),
        )
        .await
        .unwrap();
    let rows = store.notify_rows(report.id).await.unwrap();
    assert_eq!(rows.len(), 3);
    let shown = body_of(&rows[2]).run.unwrap();
    assert_eq!(
        (shown.state.as_str(), shown.attempt, shown.reason.as_deref()),
        ("timed_out", 2, Some("run.timed_out"))
    );

    // A suspended notification writes nothing.
    let current = store.notify(report.id).await.unwrap().unwrap();
    let mut suspended = notify_of(&report, &ada);
    suspended.on = NotifyOn::Always;
    suspended.suspended = Some(NotifySuspended::OwnerChanged);
    store
        .put_notify(&suspended, current.revision, NotifyWait::Keep)
        .await
        .unwrap();
    let late = run(&version, &ada);
    store.insert_run(&late).await.unwrap();
    store
        .end_run(
            &run_ended(late, RunState::Failed, T0 + 60),
            RunState::Queued,
            &notifying(caps),
        )
        .await
        .unwrap();
    assert_eq!(store.notify_rows(report.id).await.unwrap().len(), 3);
}

pub async fn an_end_that_is_not_written_writes_no_row<S: Store>(store: &S) {
    use crate::model::{Ended, NodeId};
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let (report, _) = notified(store, "report", &ada).await;
    let version = stored_version(store, &report).await;
    let caps = NotifyCaps::STANDARD;

    // The row's state is not the one expected: the end is refused, and the
    // row of the notification with it (the same transaction).
    let running = run(&version, &ada);
    store.insert_run(&running).await.unwrap();
    let wrong = store
        .end_run(
            &run_ended(running.clone(), RunState::Failed, T0 + 10),
            RunState::Running,
            &notifying(caps),
        )
        .await;
    assert_eq!(wrong, Err(StoreError::Conflict));
    assert!(store.notify_rows(report.id).await.unwrap().is_empty());
    assert_eq!(
        store.run(running.id).await.unwrap().unwrap().state,
        RunState::Queued
    );

    // `end_run_as` by a member the row does not name: nothing is written.
    let mut going = run(&version, &ada);
    going.state = RunState::Running;
    going.node_id = "node-1".to_owned();
    store.insert_run(&going).await.unwrap();
    let other = NodeId("node-2".to_owned());
    let refused = store
        .end_run_as(
            &run_ended(going.clone(), RunState::Failed, T0 + 11),
            &notifying(caps),
            &other,
            None,
        )
        .await
        .unwrap();
    assert_eq!(refused, Ended::NotMine);
    assert!(store.notify_rows(report.id).await.unwrap().is_empty());
    // The holder's end writes it.
    let holder = NodeId("node-1".to_owned());
    let Ended::Yes(ended) = store
        .end_run_as(
            &run_ended(going.clone(), RunState::Failed, T0 + 12),
            &notifying(caps),
            &holder,
            None,
        )
        .await
        .unwrap()
    else {
        panic!("the holder ends its run")
    };
    assert!(ended.notify_dropped.is_empty());
    let rows = store.notify_rows(report.id).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        body_of(&rows[0]).run.unwrap().id,
        going.id.to_string(),
        "the row is of the run that ended"
    );
}

pub async fn an_end_makes_room_by_dropping_the_oldest_row<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let (report, _) = notified(store, "report", &ada).await;
    let version = stored_version(store, &report).await;
    // The caps are lowered: 2 rows to a space.
    let caps = NotifyCaps {
        space: 2,
        dead_space: 1,
        owner: 100,
        hub: 100,
    };
    let mut ids = Vec::new();
    let mut dropped = Vec::new();
    for n in 0..3 {
        let failing = run(&version, &ada);
        ids.push(failing.id.to_string());
        store.insert_run(&failing).await.unwrap();
        let ended = store
            .end_run(
                &run_ended(failing, RunState::Failed, T0 + 10 + n),
                RunState::Queued,
                &notifying(caps),
            )
            .await
            .unwrap();
        dropped.push(ended.notify_dropped);
    }
    assert_eq!(
        dropped,
        vec![vec![], vec![], vec![(report.id, NotifyCap::Space)]]
    );
    let rows = store.notify_rows(report.id).await.unwrap();
    let kept: Vec<String> = rows.iter().map(|r| body_of(r).run.unwrap().id).collect();
    assert_eq!(
        kept,
        ids[1..],
        "the newest are kept, the oldest was dropped"
    );
    assert_eq!(store.notify(report.id).await.unwrap().unwrap().dropped, 1);
}

pub async fn a_deployment_s_end_writes_its_notification_row<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let report = space("report", &ada);
    store.insert_space(&report).await.unwrap();
    let files = bundle(&report, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    let made = store.insert_version(&super::version(&files)).await.unwrap();
    let caps = NotifyCaps::STANDARD;
    let set = store
        .put_notify(&notify_of(&report, &ada), 0, NotifyWait::Keep)
        .await
        .unwrap();

    let pending = |trigger| {
        let mut d = deployment(&files, &ada);
        d.trigger = trigger;
        d
    };
    let end = |mut d: crate::model::Deployment, state, at| {
        d.state = state;
        d.updated_at = at;
        d.finished_at = Some(at);
        d
    };

    // A failure writes a row: the error is a code, and there is no version
    // and no commit.
    let failing = pending(openseat_types::api::deployments::DeploymentTrigger::Request);
    store.lock_space(&failing).await.unwrap();
    let mut failed = end(failing.clone(), DeploymentState::Failed, T0 + 10);
    failed.error_code = Some(ErrorCode::DeployBundleRejected);
    let ended = store
        .end_deployment(&failed, DeploymentState::Queued, &facts(caps))
        .await
        .unwrap();
    assert_eq!(ended.deployment.state, DeploymentState::Failed);
    assert!(ended.notify_dropped.is_empty());
    let rows = store.notify_rows(report.id).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].event, "deployment.ended");
    let body = body_of(&rows[0]);
    assert_eq!(body.delivery, rows[0].id.to_string());
    assert!(body.run.is_none());
    let shown = body.deployment.unwrap();
    assert_eq!(shown.id, failing.id.to_string());
    assert_eq!(shown.state, "failed");
    assert_eq!(shown.error.as_deref(), Some("deploy.bundle_rejected"));
    assert_eq!(shown.trigger, "request");
    assert_eq!((shown.version, shown.commit), (None, None));
    assert_eq!(shown.finished_at.map(|t| t.as_millis()), Some(T0 + 10));

    // A success writes nothing for `failure`.
    let done = pending(openseat_types::api::deployments::DeploymentTrigger::Request);
    store.lock_space(&done).await.unwrap();
    let mut succeeded = end(done.clone(), DeploymentState::Succeeded, T0 + 20);
    succeeded.version_id = Some(made.id);
    store
        .end_deployment(&succeeded, DeploymentState::Queued, &facts(caps))
        .await
        .unwrap();
    assert_eq!(store.notify_rows(report.id).await.unwrap().len(), 1);

    // With `always`, one with the version's number, and a followed one with
    // its commit, whichever way it is written (proving or not).
    let mut always = notify_of(&report, &ada);
    always.on = NotifyOn::Always;
    always.updated_at = T0 + 21;
    store
        .put_notify(&always, set.revision, NotifyWait::Keep)
        .await
        .unwrap();
    // (A followed deployment needs a followed source to be stored; its
    // trigger word is checked on the body alone, in `notify_body`.)
    let mut followed = pending(openseat_types::api::deployments::DeploymentTrigger::Request);
    followed.source = Some(crate::model::DeploymentSource {
        repository: "acme/report".to_owned(),
        git_ref: "main".to_owned(),
        commit: "0123abcd".to_owned(),
    });
    store.lock_space(&followed).await.unwrap();
    let mut succeeded = end(followed.clone(), DeploymentState::Succeeded, T0 + 30);
    succeeded.version_id = Some(made.id);
    store
        .end_deployment(&succeeded, DeploymentState::Queued, &facts(caps))
        .await
        .unwrap();
    let rows = store.notify_rows(report.id).await.unwrap();
    assert_eq!(rows.len(), 2);
    let shown = body_of(&rows[1]).deployment.unwrap();
    assert_eq!(shown.state, "succeeded");
    assert_eq!(shown.trigger, "request");
    assert_eq!(shown.commit.as_deref(), Some("0123abcd"));
    assert_eq!(shown.version, u32::try_from(made.number).ok());
    assert_eq!(shown.error, None);

    let proved = pending(openseat_types::api::deployments::DeploymentTrigger::Rebuild);
    store.lock_space(&proved).await.unwrap();
    let mut succeeded = end(proved.clone(), DeploymentState::Failed, T0 + 40);
    succeeded.error_code = Some(ErrorCode::DeployBundleRejected);
    store
        .end_deployment_proving(
            &succeeded,
            DeploymentState::Queued,
            &crate::model::Proves {
                environment: openseat_types::id::EnvironmentId::new(),
                tree: "t.1",
            },
            &facts(caps),
        )
        .await
        .unwrap();
    let rows = store.notify_rows(report.id).await.unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(body_of(&rows[2]).deployment.unwrap().trigger, "rebuild");

    // A cancelled deployment writes nothing.
    let cancelled = pending(openseat_types::api::deployments::DeploymentTrigger::Request);
    store.lock_space(&cancelled).await.unwrap();
    store
        .end_deployment(
            &end(cancelled, DeploymentState::Cancelled, T0 + 50),
            DeploymentState::Queued,
            &facts(caps),
        )
        .await
        .unwrap();
    assert_eq!(store.notify_rows(report.id).await.unwrap().len(), 3);

    // The same transaction: an end that is refused writes no row.
    let stale = pending(openseat_types::api::deployments::DeploymentTrigger::Request);
    store.lock_space(&stale).await.unwrap();
    let refused = store
        .end_deployment(
            &end(stale.clone(), DeploymentState::Failed, T0 + 60),
            DeploymentState::Starting,
            &facts(caps),
        )
        .await;
    assert_eq!(refused, Err(StoreError::Conflict));
    assert_eq!(store.notify_rows(report.id).await.unwrap().len(), 3);
    assert_eq!(
        store.deployment(stale.id).await.unwrap().unwrap().state,
        DeploymentState::Queued
    );
}

pub async fn a_test_row_is_written_for_a_notification_that_can_be_sent<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let report = space("report", &ada);
    store.insert_space(&report).await.unwrap();
    let caps = NotifyCaps::STANDARD;
    // None set: nothing.
    let none = store
        .enqueue_notify_test(report.id, &facts(caps), T0 + 1)
        .await
        .unwrap();
    assert!(!none.written);
    let set = store
        .put_notify(&notify_of(&report, &ada), 0, NotifyWait::Keep)
        .await
        .unwrap();
    let written = store
        .enqueue_notify_test(report.id, &facts(caps), T0 + 2)
        .await
        .unwrap();
    assert!(written.written);
    let rows = store.notify_rows(report.id).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].event, "test");
    let body = body_of(&rows[0]);
    assert_eq!(body.event, NotifyEvent::Test);
    assert_eq!(body.delivery, rows[0].id.to_string());
    assert!(body.run.is_none() && body.deployment.is_none());
    assert_eq!(body.occurred_at.as_millis(), T0 + 2);
    // Suspended: nothing more.
    let mut suspended = notify_of(&report, &ada);
    suspended.suspended = Some(NotifySuspended::OwnerChanged);
    store
        .put_notify(&suspended, set.revision, NotifyWait::Keep)
        .await
        .unwrap();
    let again = store
        .enqueue_notify_test(report.id, &facts(caps), T0 + 3)
        .await
        .unwrap();
    assert!(!again.written);
    assert_eq!(store.notify_rows(report.id).await.unwrap().len(), 1);
}

pub async fn an_event_is_told_once_per_space_kind_and_hour<S: Store>(store: &S) {
    const HOUR: i64 = 3_600_000;
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let (one, _) = notified(store, "one", &ada).await;
    let (two, _) = notified(store, "two", &ada).await;
    let now = (T0 / HOUR) * HOUR + 5 * 60_000;
    // The first call in the hour wins, for each event on its own.
    assert!(
        store
            .tell_notify(one.id, NotifyTold::Failed, now)
            .await
            .unwrap()
    );
    assert!(
        !store
            .tell_notify(one.id, NotifyTold::Failed, now + 1)
            .await
            .unwrap()
    );
    assert!(
        store
            .tell_notify(one.id, NotifyTold::Dropped, now + 2)
            .await
            .unwrap()
    );
    assert!(
        !store
            .tell_notify(one.id, NotifyTold::Dropped, now + 3)
            .await
            .unwrap()
    );
    assert!(
        !store
            .tell_notify(one.id, NotifyTold::Failed, now + 50 * 60_000)
            .await
            .unwrap()
    );
    // Another space has its own.
    assert!(
        store
            .tell_notify(two.id, NotifyTold::Failed, now)
            .await
            .unwrap()
    );
    // The next hour starts over, for both.
    let next = now + HOUR;
    assert!(
        store
            .tell_notify(one.id, NotifyTold::Dropped, next)
            .await
            .unwrap()
    );
    assert!(
        store
            .tell_notify(one.id, NotifyTold::Failed, next)
            .await
            .unwrap()
    );
    assert!(
        !store
            .tell_notify(one.id, NotifyTold::Failed, next + 1)
            .await
            .unwrap()
    );
    // A space without a notification is told nothing.
    let bare = space("bare", &ada);
    store.insert_space(&bare).await.unwrap();
    assert!(
        !store
            .tell_notify(bare.id, NotifyTold::Failed, now)
            .await
            .unwrap()
    );
    assert!(
        !store
            .tell_notify(SpaceId::new(), NotifyTold::Failed, now)
            .await
            .unwrap()
    );
}

pub async fn an_event_is_told_once_under_many_callers<S: Store + Clone + 'static>(store: &S) {
    const HOUR: i64 = 3_600_000;
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let (report, _) = notified(store, "report", &ada).await;
    let now = (T0 / HOUR) * HOUR + 1;
    let mut tasks = Vec::new();
    for _ in 0..12 {
        let store = store.clone();
        let space = report.id;
        tasks.push(tokio::spawn(async move {
            store
                .tell_notify(space, NotifyTold::Dropped, now)
                .await
                .unwrap()
        }));
    }
    let mut told = 0;
    for task in tasks {
        if task.await.unwrap() {
            told += 1;
        }
    }
    assert_eq!(told, 1, "one caller in the hour is told, whichever node");
}

/// An end that a sweep of the database wrote (a member declared gone, a
/// succession at a join) wrote no row; the writer of its log asks for it,
/// once.
pub async fn an_end_written_by_a_sweep_is_told_once<S: Store>(store: &S) {
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    let report = space("report", &ada);
    store.insert_space(&report).await.unwrap();
    let files = bundle(&report, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    store
        .put_notify(&notify_of(&report, &ada), 0, NotifyWait::Keep)
        .await
        .unwrap();
    let pending = deployment(&files, &ada);
    store.lock_space(&pending).await.unwrap();
    let mut failed = pending.clone();
    failed.state = DeploymentState::Failed;
    failed.error_code = Some(ErrorCode::DeployInterrupted);
    failed.updated_at = T0 + 10;
    failed.finished_at = Some(T0 + 10);
    store
        .update_deployment(&failed, DeploymentState::Queued)
        .await
        .unwrap();
    assert!(store.notify_rows(report.id).await.unwrap().is_empty());
    store
        .enqueue_deployment_notify(pending.id, &facts(NotifyCaps::STANDARD))
        .await
        .unwrap();
    store
        .enqueue_deployment_notify(pending.id, &facts(NotifyCaps::STANDARD))
        .await
        .unwrap();
    let rows = store.notify_rows(report.id).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        body_of(&rows[0]).deployment.unwrap().id,
        pending.id.to_string()
    );
    // The row is delivered and gone: a replay of the end tells nothing.
    let revision = store.notify(report.id).await.unwrap().unwrap().revision;
    assert!(
        store
            .notify_delivered(report.id, revision, rows[0].id, "200", T0 + 20)
            .await
            .unwrap()
    );
    store
        .enqueue_deployment_notify(pending.id, &facts(NotifyCaps::STANDARD))
        .await
        .unwrap();
    assert!(store.notify_rows(report.id).await.unwrap().is_empty());

    // An end that the task stored with its row is not told again by the
    // writer of its log, delivered or not.
    let second = deployment(&files, &ada);
    store.lock_space(&second).await.unwrap();
    let mut ended = second.clone();
    ended.state = DeploymentState::Failed;
    ended.error_code = Some(ErrorCode::DeployBundleRejected);
    ended.updated_at = T0 + 30;
    ended.finished_at = Some(T0 + 30);
    store
        .end_deployment(
            &ended,
            DeploymentState::Queued,
            &facts(NotifyCaps::STANDARD),
        )
        .await
        .unwrap();
    assert_eq!(store.notify_rows(report.id).await.unwrap().len(), 1);
    store
        .enqueue_deployment_notify(second.id, &facts(NotifyCaps::STANDARD))
        .await
        .unwrap();
    assert_eq!(store.notify_rows(report.id).await.unwrap().len(), 1);

    // Two writers of one sweep's end at once write one row.
    let third = deployment(&files, &ada);
    store.lock_space(&third).await.unwrap();
    let mut gone = third.clone();
    gone.state = DeploymentState::Failed;
    gone.error_code = Some(ErrorCode::DeployInterrupted);
    gone.updated_at = T0 + 40;
    gone.finished_at = Some(T0 + 40);
    store
        .update_deployment(&gone, DeploymentState::Queued)
        .await
        .unwrap();
    let told = facts(NotifyCaps::STANDARD);
    let (a, b) = tokio::join!(
        store.enqueue_deployment_notify(third.id, &told),
        store.enqueue_deployment_notify(third.id, &told)
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(store.notify_rows(report.id).await.unwrap().len(), 2);
}

/// The spaces of one galaxy share the owner's cap, as those of one account
/// do; another owner's rows do not count, not even those of an owner of
/// another kind with the same id.
pub async fn the_notifications_cap_counts_per_galaxy<S: Store>(store: &S) {
    use super::{galaxy, galaxy_member};
    use crate::model::Principal;
    let ada = user("ada");
    store.insert_user(&ada).await.unwrap();
    // The id of the account and of the galaxy are the same text.
    let mut analytics = galaxy("analytics");
    analytics.id = GalaxyId::from_uuid(ada.id.as_uuid());
    let finance = galaxy("finance");
    for made in [&analytics, &finance] {
        let first = galaxy_member(made, Principal::User(ada.id), "owner");
        store.insert_galaxy(made, &first, 9).await.unwrap();
    }
    let mut spaces = Vec::new();
    for (name, owner) in [
        ("g1", Owner::Galaxy(analytics.id)),
        ("g2", Owner::Galaxy(analytics.id)),
        ("f1", Owner::Galaxy(finance.id)),
        ("a1", Owner::User(ada.id)),
    ] {
        let made = Space {
            owner,
            ..space(name, &ada)
        };
        match owner {
            Owner::User(_) => store.insert_space(&made).await.unwrap(),
            _ => store.insert_space_in_galaxy(&made, ada.id).await.unwrap(),
        }
        let put = store
            .put_notify(&notify_of(&made, &ada), 0, NotifyWait::Keep)
            .await
            .unwrap();
        assert_eq!(put.owner, owner);
        assert_eq!(store.notify(made.id).await.unwrap(), Some(put));
        spaces.push(made.id);
    }
    let caps = NotifyCaps {
        space: 10,
        dead_space: 1,
        owner: 3,
        hub: 100,
    };
    let mut at = T0;
    let mut write = async |space| {
        at += 1;
        let out = store
            .enqueue_notify(space, "run.ended", "{}", at, &caps)
            .await
            .unwrap();
        assert!(out.written);
        out.dropped
    };
    let [g1, g2, f1, a1] = spaces[..] else {
        panic!("four spaces")
    };
    for space in [g1, g1, g2, f1, f1, f1, a1, a1, a1] {
        assert_eq!(write(space).await, []);
    }
    assert_eq!(write(g2).await, [(g1, NotifyCap::Owner)]);
    assert_eq!(write(a1).await, [(a1, NotifyCap::Owner)]);
    assert_eq!(write(f1).await, [(f1, NotifyCap::Owner)]);
    for (space, rows) in [(g1, 1), (g2, 2), (f1, 3), (a1, 3)] {
        assert_eq!(store.notify_rows(space).await.unwrap().len(), rows);
    }
}
