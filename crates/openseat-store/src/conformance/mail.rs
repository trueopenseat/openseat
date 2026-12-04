//! Mail: a space's settings, the outbox written with the end of a run,
//! the hourly counts, and a user's own switch.

use super::runs::run;
use super::schedules::stored_version;
use super::{T0, space, user};
use crate::model::{MailCount, MailKind, Run, SpaceMail};
use crate::repo::{Store, StoreError};
use openseat_types::api::runs::RunState;
use openseat_types::error::ErrorCode;
use openseat_types::id::{SpaceId, UserId};

const HOUR: i64 = 3_600_000;

fn settings(space: SpaceId, by: UserId, success: &[&str], failure: &[&str]) -> SpaceMail {
    SpaceMail {
        space_id: space,
        created_at: T0,
        updated_at: T0,
        revision: 1,
        on_success: success.iter().map(|s| (*s).to_owned()).collect(),
        on_failure: failure.iter().map(|s| (*s).to_owned()).collect(),
        set_by: Some(by),
    }
}

/// A run that went and ends as `state` at `at`.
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
        store.put_mail_settings(&gone).await.unwrap_err(),
        StoreError::NotFound
    );

    let first = settings(
        report.id,
        alice.id,
        &["viewers", "finance@example.com"],
        &["owner"],
    );
    let stored = store.put_mail_settings(&first).await.unwrap().unwrap();
    assert_eq!(stored.on_success, first.on_success);
    assert_eq!(stored.revision, 1);
    let mut second = first.clone();
    second.on_failure = vec!["owner".into(), "collaborators".into()];
    second.updated_at = T0 + 1;
    let stored = store.put_mail_settings(&second).await.unwrap().unwrap();
    assert_eq!(stored.revision, 2);
    assert_eq!(stored.created_at, T0);
    assert_eq!(stored.on_failure, second.on_failure);

    // A run that fails writes one row per entry of `on_failure`, in the
    // update that records its end.
    let queued = run(&version, &alice);
    store.insert_run(&queued).await.unwrap();
    let failed = ended(queued.clone(), RunState::Failed, T0 + 5);
    let stored = store
        .end_run(&failed, RunState::Queued, Some(MailKind::Failure))
        .await
        .unwrap();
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
        .end_run(&failed, RunState::Queued, Some(MailKind::Failure))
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
            None,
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
    store.delete_mail(&ids[..1]).await.unwrap();
    assert_eq!(store.mail_of_run(queued.id).await.unwrap().len(), 1);

    // Rows for a run whose end is already stored.
    let succeeded = ended(run(&version, &alice), RunState::Succeeded, T0 + 7);
    store.insert_run(&succeeded).await.unwrap();
    store
        .enqueue_mail(&succeeded, MailKind::Success, T0 + 8)
        .await
        .unwrap();
    let rows = store.mail_of_run(succeeded.id).await.unwrap();
    let entries: Vec<&str> = rows.iter().map(|r| r.entry.as_str()).collect();
    assert_eq!(entries, ["viewers", "finance@example.com"]);
    assert_eq!(rows[0].next_attempt_at, T0 + 8);

    // Two empty lists remove the settings; the outbox stays.
    let none = settings(report.id, alice.id, &[], &[]);
    assert_eq!(store.put_mail_settings(&none).await.unwrap(), None);
    assert_eq!(store.mail_settings(report.id).await.unwrap(), None);
    assert_eq!(store.mail_of_run(succeeded.id).await.unwrap().len(), 2);

    // Deleting the space takes its settings, outbox and counts.
    store.put_mail_settings(&first).await.unwrap();
    store
        .add_mail_count(Some(report.id), T0, 1, 0)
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
        .add_mail_count(Some(report.id), hour, 2, 0)
        .await
        .unwrap();
    assert_eq!(before, MailCount::default());
    let before = store
        .add_mail_count(Some(report.id), hour, 1, 3)
        .await
        .unwrap();
    assert_eq!(
        before,
        MailCount {
            sent: 2,
            dropped: 0
        }
    );
    // The Hub's count is apart from the space's, and so is the next hour.
    store.add_mail_count(None, hour, 5, 0).await.unwrap();
    store.add_mail_count(None, hour, 1, 0).await.unwrap();
    store
        .add_mail_count(Some(report.id), hour + HOUR, 1, 0)
        .await
        .unwrap();
    assert_eq!(
        store.mail_count(Some(report.id), hour).await.unwrap(),
        MailCount {
            sent: 3,
            dropped: 3
        }
    );
    assert_eq!(
        store.mail_count(None, hour).await.unwrap(),
        MailCount {
            sent: 6,
            dropped: 0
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
        MailCount {
            sent: 1,
            dropped: 0
        }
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
