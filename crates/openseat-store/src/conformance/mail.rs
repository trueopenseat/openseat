//! Mail: a space's settings, the outbox written with the end of a run,
//! the hourly counts, and a user's own switch.

use super::concurrency::{Rounds, at_once};
use super::runs::run;
use super::schedules::stored_version;
use super::{T0, space, user};
use crate::model::{EndWrites, MailCount, MailKind, OUTBOX_PER_SPACE, Run, SpaceMail};
use crate::repo::{MailRepo, Store, StoreError};
use openseat_types::api::runs::RunState;
use openseat_types::error::ErrorCode;
use openseat_types::id::{SpaceId, UserId};

const HOUR: i64 = 3_600_000;

pub fn settings(space: SpaceId, by: UserId, success: &[&str], failure: &[&str]) -> SpaceMail {
    SpaceMail {
        space_id: space,
        variant: String::new(),
        created_at: T0,
        updated_at: T0,
        revision: 1,
        on_success: success.iter().map(|s| (*s).to_owned()).collect(),
        on_failure: failure.iter().map(|s| (*s).to_owned()).collect(),
        set_by: Some(by),
    }
}

/// A run that went and ends as `state` at `at`.
fn counted(sent: i64, dropped: i64, exempt: i64) -> MailCount {
    MailCount {
        sent,
        dropped,
        exempt,
        follow: 0,
    }
}

fn mailing(kind: MailKind) -> EndWrites {
    EndWrites {
        unit: None,
        mail: Some(kind),
        retry: None,
        notify: None,
    }
}

fn ended(mut run: Run, state: RunState, at: i64) -> Run {
    run.state = state;
    run.started_at = Some(T0);
    run.finished_at = Some(at);
    run.updated_at = at;
    run.reason = (state == RunState::Failed).then_some(ErrorCode::RunFailed);
    run
}

pub async fn settings_and_the_outbox_written_with_a_run_s_end<S: Store>(store: &S) {
    let alice = user("alice");
    store.insert_user(&alice).await.unwrap();
    let report = space("report", &alice);
    store.insert_space(&report).await.unwrap();
    let version = stored_version(store, &report).await;

    // No settings yet, and none for a space that does not exist.
    assert_eq!(store.mail_settings(report.id).await.unwrap(), None);
    let gone = settings(SpaceId::new(), alice.id, &["owner"], &[]);
    assert_eq!(
        store.put_mail_settings(&gone, 0).await.unwrap_err(),
        StoreError::NotFound
    );

    let first = settings(
        report.id,
        alice.id,
        &["viewers", "finance@example.com"],
        &["owner"],
    );
    let stored = store.put_mail_settings(&first, 0).await.unwrap().unwrap();
    assert_eq!(stored.on_success, first.on_success);
    assert_eq!(stored.revision, 1);
    // A change made with a revision that is not the stored one is refused.
    for stale in [0, 2] {
        assert_eq!(
            store.put_mail_settings(&first, stale).await.unwrap_err(),
            StoreError::Conflict
        );
    }
    let mut second = first.clone();
    second.on_failure = vec!["owner".into(), "collaborators".into()];
    second.updated_at = T0 + 1;
    let stored = store.put_mail_settings(&second, 1).await.unwrap().unwrap();
    assert_eq!(stored.revision, 2);
    assert_eq!(stored.created_at, T0);
    assert_eq!(stored.on_failure, second.on_failure);

    // A run that fails writes one row per entry of `on_failure`, in the
    // update that records its end.
    let queued = run(&version, &alice);
    store.insert_run(&queued).await.unwrap();
    let failed = ended(queued.clone(), RunState::Failed, T0 + 5);
    let stored = store
        .end_run(&failed, RunState::Queued, &mailing(MailKind::Failure))
        .await
        .unwrap();
    assert_eq!((stored.retry, stored.unwritten), (None, 0));
    let stored = stored.run;
    assert_eq!(stored.state, RunState::Failed);
    assert_eq!(stored.revision, 2);
    let rows = store.mail_of_run(queued.id).await.unwrap();
    let entries: Vec<&str> = rows.iter().map(|r| r.entry.as_str()).collect();
    assert_eq!(entries, ["owner", "collaborators"]);
    for row in &rows {
        assert_eq!(row.kind, MailKind::Failure);
        assert_eq!(row.attempts, 0);
        assert_eq!(row.next_attempt_at, T0 + 5);
        assert_eq!(row.result, RunState::Failed);
        assert_eq!(row.reason, Some(ErrorCode::RunFailed));
        assert_eq!(row.version_number, version.number);
        assert_eq!((row.started_at, row.finished_at), (Some(T0), Some(T0 + 5)));
        assert!(row.done.is_empty());
        assert_eq!(row.given_up, 0);
    }

    // An end that loses the race writes nothing, not even mail.
    let again = store
        .end_run(&failed, RunState::Queued, &mailing(MailKind::Failure))
        .await
        .unwrap_err();
    assert_eq!(again, StoreError::Conflict);
    assert_eq!(store.mail_of_run(queued.id).await.unwrap().len(), 2);

    // Without a kind, or without a list, nothing goes to the outbox.
    let quiet = run(&version, &alice);
    store.insert_run(&quiet).await.unwrap();
    store
        .end_run(
            &ended(quiet.clone(), RunState::Cancelled, T0 + 6),
            RunState::Queued,
            &EndWrites::default(),
        )
        .await
        .unwrap();
    assert!(store.mail_of_run(quiet.id).await.unwrap().is_empty());

    // Due rows, oldest first; postponed rows are not due until their time.
    let due = store.due_mail(T0 + 5, 100).await.unwrap();
    assert_eq!(due.len(), 2);
    assert!(store.due_mail(T0 + 4, 100).await.unwrap().is_empty());
    assert_eq!(store.due_mail(T0 + 5, 1).await.unwrap().len(), 1);
    let ids: Vec<_> = due.iter().map(|r| r.id).collect();
    store
        .postpone_mail(&ids, 1, T0 + 60_000, &["a@example.com".to_owned()], 2)
        .await
        .unwrap();
    assert!(store.due_mail(T0 + 59_999, 100).await.unwrap().is_empty());
    let later = store.due_mail(T0 + 60_000, 100).await.unwrap();
    assert_eq!(later.len(), 2);
    assert_eq!(later[0].attempts, 1);
    assert_eq!(later[0].done, ["a@example.com"]);
    assert_eq!(later[1].given_up, 2);
    // What the run has dealt with goes on every row of the run.
    store
        .mark_mail_done(queued.id, &["b@example.com".to_owned()], 3)
        .await
        .unwrap();
    for row in store.mail_of_run(queued.id).await.unwrap() {
        assert_eq!(
            (row.done.as_slice(), row.given_up),
            (&["b@example.com".to_owned()][..], 3)
        );
        assert_eq!(row.attempts, 1);
    }
    store.delete_mail(&ids[..1]).await.unwrap();
    assert_eq!(store.mail_of_run(queued.id).await.unwrap().len(), 1);

    // A run tried again: the retry is stored with the end, and no mail
    // is written. A retry that cannot be stored (here: one that exists
    // already) leaves the end, with its mail.
    let first_try = run(&version, &alice);
    store.insert_run(&first_try).await.unwrap();
    let mut retry = run(&version, &alice);
    retry.retry_of = Some(first_try.id);
    let ended_once = store
        .end_run(
            &ended(first_try.clone(), RunState::Failed, T0 + 7),
            RunState::Queued,
            &EndWrites {
                unit: None,
                mail: Some(MailKind::Failure),
                retry: Some(retry.clone()),
                notify: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(ended_once.retry.as_ref().map(|r| r.id), Some(retry.id));
    assert_eq!(
        store.run(retry.id).await.unwrap().unwrap().retry_of,
        Some(first_try.id)
    );
    assert!(store.mail_of_run(first_try.id).await.unwrap().is_empty());
    let queued = run(&version, &alice);
    store.insert_run(&queued).await.unwrap();
    let succeeded = ended(queued, RunState::Succeeded, T0 + 7);
    let ended_once = store
        .end_run(
            &succeeded,
            RunState::Queued,
            &EndWrites {
                unit: None,
                mail: Some(MailKind::Success),
                retry: Some(retry.clone()),
                notify: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(ended_once.retry, None);
    assert_eq!(ended_once.run.state, RunState::Succeeded);
    let rows = store.mail_of_run(succeeded.id).await.unwrap();
    let entries: Vec<&str> = rows.iter().map(|r| r.entry.as_str()).collect();
    assert_eq!(entries, ["viewers", "finance@example.com"]);
    assert_eq!(rows[0].next_attempt_at, T0 + 7);

    // Two empty lists remove the settings; the outbox stays.
    let none = settings(report.id, alice.id, &[], &[]);
    assert_eq!(store.put_mail_settings(&none, 2).await.unwrap(), None);
    assert_eq!(store.mail_settings(report.id).await.unwrap(), None);
    assert_eq!(store.mail_of_run(succeeded.id).await.unwrap().len(), 2);

    // Deleting the space takes its settings, outbox and counts.
    store.put_mail_settings(&first, 0).await.unwrap();
    store
        .add_mail_count(Some(report.id), T0, counted(1, 0, 0))
        .await
        .unwrap();
    let current = store.space(report.id).await.unwrap().unwrap();
    store
        .delete_space_cascade(report.id, current.revision)
        .await
        .unwrap();
    assert_eq!(store.mail_settings(report.id).await.unwrap(), None);
    assert!(store.mail_of_run(succeeded.id).await.unwrap().is_empty());
    assert!(store.due_mail(i64::MAX, 100).await.unwrap().is_empty());
    assert_eq!(
        store.mail_count(Some(report.id), T0).await.unwrap(),
        MailCount::default()
    );
}

pub async fn a_space_with_a_full_outbox_gets_no_more_rows<S: Store>(store: &S) {
    let alice = user("alice");
    store.insert_user(&alice).await.unwrap();
    let report = space("report", &alice);
    store.insert_space(&report).await.unwrap();
    let version = stored_version(store, &report).await;
    let mut list: Vec<String> = (0..20).map(|i| format!("p{i}@example.com")).collect();
    list.extend(["owner", "collaborators", "viewers"].map(str::to_owned));
    let list: Vec<&str> = list.iter().map(String::as_str).collect();
    store
        .put_mail_settings(&settings(report.id, alice.id, &list, &list), 0)
        .await
        .unwrap();
    let per_run = list.len();
    let fit = usize::try_from(OUTBOX_PER_SPACE).unwrap() / per_run;
    for i in 0..=fit {
        let queued = run(&version, &alice);
        store.insert_run(&queued).await.unwrap();
        let at = T0 + 1 + i64::try_from(i).unwrap();
        let ended_now = store
            .end_run(
                &ended(queued.clone(), RunState::Succeeded, at),
                RunState::Queued,
                &mailing(MailKind::Success),
            )
            .await
            .unwrap();
        let rows = store.mail_of_run(queued.id).await.unwrap().len();
        if i < fit {
            assert_eq!((rows, ended_now.unwritten), (per_run, 0), "run {i}");
        } else {
            // One more run's rows would go beyond the cap: none is written.
            assert_eq!((rows, ended_now.unwritten), (0, per_run));
            assert_eq!(ended_now.run.state, RunState::Succeeded);
        }
    }
    // The owner's failure row is written all the same; the others not.
    let failing = run(&version, &alice);
    store.insert_run(&failing).await.unwrap();
    let ended_now = store
        .end_run(
            &ended(failing.clone(), RunState::Failed, T0 + 1000),
            RunState::Queued,
            &mailing(MailKind::Failure),
        )
        .await
        .unwrap();
    let rows = store.mail_of_run(failing.id).await.unwrap();
    assert_eq!(ended_now.unwritten, per_run - 1);
    assert_eq!(
        rows.iter().map(|r| r.entry.as_str()).collect::<Vec<_>>(),
        ["owner"]
    );
}

pub async fn hourly_counts_and_the_switch_of_a_user<S: Store>(store: &S) {
    let alice = user("alice");
    store.insert_user(&alice).await.unwrap();
    let report = space("report", &alice);
    store.insert_space(&report).await.unwrap();

    let hour = T0 - T0 % HOUR;
    assert_eq!(
        store.mail_count(None, hour).await.unwrap(),
        MailCount::default()
    );
    let before = store
        .add_mail_count(Some(report.id), hour, counted(2, 0, 0))
        .await
        .unwrap();
    assert_eq!(before, MailCount::default());
    let before = store
        .add_mail_count(Some(report.id), hour, counted(1, 3, 0))
        .await
        .unwrap();
    assert_eq!(before, counted(2, 0, 0));
    // The Hub's count is apart from the space's, and so is the next hour.
    store
        .add_mail_count(None, hour, counted(5, 0, 0))
        .await
        .unwrap();
    store
        .add_mail_count(None, hour, counted(1, 0, 0))
        .await
        .unwrap();
    store
        .add_mail_count(Some(report.id), hour + HOUR, counted(1, 0, 0))
        .await
        .unwrap();
    assert_eq!(
        store.mail_count(Some(report.id), hour).await.unwrap(),
        counted(3, 3, 0)
    );
    assert_eq!(
        store.mail_count(None, hour).await.unwrap(),
        counted(6, 0, 0)
    );
    // The owner's failure mails are counted apart.
    let before = store
        .add_mail_count(Some(report.id), hour, counted(0, 0, 2))
        .await
        .unwrap();
    assert_eq!(before, counted(3, 3, 0));
    assert_eq!(
        store.mail_count(Some(report.id), hour).await.unwrap(),
        counted(3, 3, 2)
    );
    // So are the mails about commits that following gave up on.
    let follow = MailCount {
        follow: 1,
        ..MailCount::default()
    };
    store
        .add_mail_count(Some(report.id), hour, follow)
        .await
        .unwrap();
    assert_eq!(
        store.mail_count(Some(report.id), hour).await.unwrap(),
        MailCount {
            follow: 1,
            ..counted(3, 3, 2)
        }
    );
    assert_eq!(
        store.delete_mail_counts_before(hour + HOUR).await.unwrap(),
        2
    );
    assert_eq!(
        store.mail_count(None, hour).await.unwrap(),
        MailCount::default()
    );
    assert_eq!(
        store
            .mail_count(Some(report.id), hour + HOUR)
            .await
            .unwrap(),
        counted(1, 0, 0)
    );

    // A user's switch.
    assert!(!store.user(alice.id).await.unwrap().unwrap().mail_off);
    let off = store.set_mail_off(alice.id, true, T0 + 1).await.unwrap();
    assert!(off.mail_off);
    assert_eq!(off.revision, alice.revision + 1);
    // The same value again changes nothing.
    let same = store.set_mail_off(alice.id, true, T0 + 2).await.unwrap();
    assert_eq!(same.revision, off.revision);
    // An update of other fields keeps it.
    let mut renamed = same.clone();
    renamed.email = Some("alice@example.com".into());
    store.update_user(&renamed).await.unwrap();
    assert!(store.user(alice.id).await.unwrap().unwrap().mail_off);
    let on = store.set_mail_off(alice.id, false, T0 + 3).await.unwrap();
    assert!(!on.mail_off);
    assert_eq!(
        store
            .set_mail_off(UserId::new(), true, T0)
            .await
            .unwrap_err(),
        StoreError::NotFound
    );
}

/// A mail to a source owner about a commit following gave up (stage 3a):
/// a row without a run, which names the owner and the commit.
pub async fn a_follow_mail_has_no_run<S: Store>(store: &S) {
    let alice = user("alice");
    store.insert_user(&alice).await.unwrap();
    let report = space("report", &alice);
    store.insert_space(&report).await.unwrap();
    store
        .enqueue_follow_mail(
            report.id,
            alice.id,
            "c0ffee",
            ErrorCode::SourceRejected,
            None,
            T0,
        )
        .await
        .unwrap();
    let due = store.due_mail(T0, 10).await.unwrap();
    assert_eq!(due.len(), 1);
    let row = &due[0];
    assert_eq!(row.kind, MailKind::FollowFailed);
    assert_eq!(row.run_id, None);
    assert_eq!(row.deployment_id, None);
    assert_eq!(row.commit.as_deref(), Some("c0ffee"));
    assert_eq!(row.entry, alice.id.to_string());
    assert_eq!(row.reason, Some(ErrorCode::SourceRejected));
    store.delete_mail(&[row.id]).await.unwrap();
    assert!(store.due_mail(T0, 10).await.unwrap().is_empty());
}

/// The settings of a variant (stage 3d): a row of its own, beside the
/// default's, with its own revision; the end of a variant's run uses its
/// lists, or else the default's `on_failure` for a failure and nothing on
/// success (C24). The rows name the variant.
pub async fn a_variant_has_mail_settings_of_its_own<S: Store>(store: &S) {
    let alice = user("alice");
    store.insert_user(&alice).await.unwrap();
    let report = space("report", &alice);
    store.insert_space(&report).await.unwrap();
    let version = stored_version(store, &report).await;
    let of = |variant: &str, success: &[&str], failure: &[&str]| SpaceMail {
        variant: variant.to_owned(),
        ..settings(report.id, alice.id, success, failure)
    };
    let default = of("", &["viewers"], &["owner", "ops@example.test"]);
    store.put_mail_settings(&default, 0).await.unwrap();
    assert_eq!(
        store
            .variant_mail_settings(report.id, "apac")
            .await
            .unwrap(),
        None
    );
    let apac = store
        .put_mail_settings(&of("apac", &["apac-sales@example.test"], &[]), 0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((apac.variant.as_str(), apac.revision), ("apac", 1));
    // Each row has its own revision.
    assert_eq!(
        store
            .put_mail_settings(&of("apac", &["owner"], &[]), 2)
            .await
            .unwrap_err(),
        StoreError::Conflict
    );
    let stored = store.mail_settings(report.id).await.unwrap().unwrap();
    assert_eq!((stored.variant.as_str(), stored.revision), ("", 1));
    assert_eq!(stored.on_success, ["viewers"]);
    assert_eq!(
        store
            .variant_mail_settings(report.id, "apac")
            .await
            .unwrap()
            .unwrap(),
        apac
    );

    let end = |variant: &'static str, state: RunState, kind: MailKind| {
        let version = version.clone();
        let alice = alice.clone();
        async move {
            let mut queued = run(&version, &alice);
            queued.variant = variant.to_owned();
            store.insert_run(&queued).await.unwrap();
            store
                .end_run(
                    &ended(queued.clone(), state, T0 + 9),
                    RunState::Queued,
                    &mailing(kind),
                )
                .await
                .unwrap();
            store.mail_of_run(queued.id).await.unwrap()
        }
    };
    let entries = |rows: &[crate::model::OutboxRow]| {
        rows.iter()
            .map(|r| (r.entry.clone(), r.variant.clone()))
            .collect::<Vec<_>>()
    };
    let pair = |entry: &str, variant: &str| (entry.to_owned(), variant.to_owned());
    // A variant with settings of its own: its lists, and the rows name it.
    let rows = end("apac", RunState::Succeeded, MailKind::Success).await;
    assert_eq!(entries(&rows), [pair("apac-sales@example.test", "apac")]);
    // Its `on_failure` is empty: a failure mails nobody, not the default's.
    let rows = end("apac", RunState::Failed, MailKind::Failure).await;
    assert!(rows.is_empty());
    // A variant without settings: failures to the default's `on_failure`,
    // successes to nobody.
    let rows = end("emea", RunState::Failed, MailKind::Failure).await;
    assert_eq!(
        entries(&rows),
        [pair("owner", "emea"), pair("ops@example.test", "emea")]
    );
    let rows = end("emea", RunState::Succeeded, MailKind::Success).await;
    assert!(rows.is_empty());
    // The default's runs keep the default's lists.
    let rows = end("", RunState::Succeeded, MailKind::Success).await;
    assert_eq!(entries(&rows), [pair("viewers", "")]);
    // Removing the variant's settings leaves the default's.
    assert_eq!(
        store
            .put_mail_settings(&of("apac", &[], &[]), 1)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .variant_mail_settings(report.id, "apac")
            .await
            .unwrap(),
        None
    );
    assert!(store.mail_settings(report.id).await.unwrap().is_some());
    // Deleting the space takes every row.
    store
        .put_mail_settings(&of("apac", &["owner"], &[]), 0)
        .await
        .unwrap();
    let current = store.space(report.id).await.unwrap().unwrap();
    store
        .delete_space_cascade(report.id, current.revision)
        .await
        .unwrap();
    assert_eq!(
        store
            .variant_mail_settings(report.id, "apac")
            .await
            .unwrap(),
        None
    );
}

/// Round after round, 16 writers add to the Hub's own count of an hour at
/// once, and 4 to a space's. Each count is one row with the exact total,
/// and each writer is told a different count before its own.
pub async fn the_hubs_hourly_count_under_many_writers<S: Store + Clone + 'static>(store: &S) {
    let alice = user("alice");
    store.insert_user(&alice).await.unwrap();
    let report = space("report", &alice);
    store.insert_space(&report).await.unwrap();
    hourly_counts_raced(store, report.id).await;
}

/// The race of [`the_hubs_hourly_count_under_many_writers`] on a space
/// that is stored already. Apart, so that a test can run it on a method
/// of its own.
pub async fn hourly_counts_raced<M: MailRepo + Clone + 'static>(store: &M, space: SpaceId) {
    const HUB_WRITERS: usize = 16;
    const SPACE_WRITERS: usize = 4;
    let first = T0 - T0 % HOUR;
    for round in Rounds::new() {
        let hour = first + round as i64 * HOUR;
        let befores = at_once(HUB_WRITERS + SPACE_WRITERS, |n| {
            let store = store.clone();
            let whose = (n >= HUB_WRITERS).then_some(space);
            let add = counted(1, (n % 2) as i64, 0);
            async move { (whose, store.add_mail_count(whose, hour, add).await) }
        })
        .await;
        // The Hub's first: its key has no space, which a unique rule of a
        // database may not hold to.
        for (whose, writers) in [(None, HUB_WRITERS), (Some(space), SPACE_WRITERS)] {
            let mut sent: Vec<i64> = befores
                .iter()
                .filter(|(w, _)| *w == whose)
                .map(|(_, before)| match before {
                    Ok(before) => before.sent,
                    Err(e) => panic!("round {round}: a count of {whose:?} was not added: {e}"),
                })
                .collect();
            sent.sort_unstable();
            assert_eq!(
                sent,
                (0..writers as i64).collect::<Vec<_>>(),
                "round {round}: each writer of {whose:?} is told another count before its own"
            );
            assert_eq!(
                store.mail_count(whose, hour).await.unwrap(),
                counted(writers as i64, writers as i64 / 2, 0),
                "round {round}: the total of {whose:?}"
            );
        }
        // One row for the Hub and one for the space, and no more.
        assert_eq!(
            store.delete_mail_counts_before(hour + HOUR).await.unwrap(),
            2,
            "round {round}: the hour has one row for the Hub and one for the space"
        );
    }
}
