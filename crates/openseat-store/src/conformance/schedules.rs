//! Schedules: the row that follows the settings, and the mark that a
//! firing moves once.

use super::runs::run;
use super::{T0, bundle, space, user, version};
use crate::model::{Run, ScheduleRow, Space, SpaceKind, Version};
use crate::repo::Store;
use openseat_types::api::runs::RunTrigger;
use openseat_types::schedule::Missed;
use openseat_types::settings::JobSettings;

const MINUTE: i64 = 60_000;

fn with_schedule(mut space: Space, fields: Option<&str>, zone: Option<&str>) -> Space {
    space.settings.job = JobSettings {
        schedule: fields.map(str::to_owned),
        timezone: zone.map(str::to_owned),
        ..JobSettings::default()
    };
    space
}

async fn row<S: Store>(store: &S, space: &Space) -> Option<ScheduleRow> {
    store.schedule(space.id).await.unwrap()
}

/// Writes the space at `at`, as a change of its settings would.
async fn write<S: Store>(store: &S, space: &Space, at: i64) -> Space {
    let mut next = store.space(space.id).await.unwrap().unwrap();
    next.settings = space.settings.clone();
    next.updated_at = at;
    store.update_space(&next).await.unwrap()
}

pub(crate) fn fired(of: &Version, at: i64) -> Run {
    let mut run = run(of, &user("nobody"));
    run.trigger = RunTrigger::Schedule;
    run.requested_by = None;
    run.scheduled_for = Some(at);
    run
}

pub(crate) async fn stored_version<S: Store>(store: &S, space: &Space) -> Version {
    let files = bundle(space, "sha256:aaaa");
    store.insert_bundle(&files).await.unwrap();
    store.insert_version(&version(&files)).await.unwrap()
}

pub async fn the_row_follows_the_settings<S: Store>(store: &S) {
    let alice = user("alice");
    store.insert_user(&alice).await.unwrap();
    // A space created with a schedule has a row whose mark is its
    // creation.
    let mut nightly = with_schedule(space("nightly", &alice), Some("0 2 * * *"), None);
    nightly.kind = SpaceKind::Job;
    store.insert_space(&nightly).await.unwrap();
    let first = row(store, &nightly).await.expect("a row");
    assert_eq!((first.mark, first.paused), (T0, false));
    assert_eq!(first.last_fired_at, None);
    // `missed` and a spelling of the same zone leave the mark.
    let mut same = with_schedule(nightly.clone(), Some("0  2 * * *"), Some("utc"));
    same.settings.job.missed = Some(Missed::RunOnce);
    write(store, &same, T0 + MINUTE).await;
    assert_eq!(row(store, &nightly).await.unwrap().mark, T0);
    // Other fields or another zone move it to the time of the write.
    let warsaw = with_schedule(nightly.clone(), Some("0 2 * * *"), Some("Europe/Warsaw"));
    write(store, &warsaw, T0 + 2 * MINUTE).await;
    assert_eq!(row(store, &nightly).await.unwrap().mark, T0 + 2 * MINUTE);
    let later = with_schedule(nightly.clone(), Some("0 3 * * *"), Some("Europe/Warsaw"));
    write(store, &later, T0 + 3 * MINUTE).await;
    assert_eq!(row(store, &nightly).await.unwrap().mark, T0 + 3 * MINUTE);
    // Pausing is kept across a write of the same schedule.
    let paused = store
        .set_schedule_paused(nightly.id, true, T0 + 4 * MINUTE)
        .await
        .unwrap()
        .unwrap();
    assert!(paused.paused);
    write(store, &later, T0 + 5 * MINUTE).await;
    assert!(row(store, &nightly).await.unwrap().paused);
    // Settings without a schedule delete the row; one set again starts
    // afresh.
    write(
        store,
        &with_schedule(nightly.clone(), None, None),
        T0 + 6 * MINUTE,
    )
    .await;
    assert_eq!(row(store, &nightly).await, None);
    assert_eq!(
        store
            .set_schedule_paused(nightly.id, true, T0 + 6 * MINUTE)
            .await
            .unwrap(),
        None
    );
    write(store, &later, T0 + 7 * MINUTE).await;
    let again = row(store, &nightly).await.unwrap();
    assert_eq!((again.mark, again.paused), (T0 + 7 * MINUTE, false));
    // A deployment of a job writes the settings with the active version.
    let v1 = stored_version(store, &nightly).await;
    let mut active = store.space(nightly.id).await.unwrap().unwrap();
    active.active_version_id = Some(v1.id);
    active.settings = with_schedule(nightly.clone(), Some("0 4 * * *"), None).settings;
    active.updated_at = T0 + 8 * MINUTE;
    store.activate_job_version(&active, None).await.unwrap();
    assert_eq!(row(store, &nightly).await.unwrap().mark, T0 + 8 * MINUTE);
    assert_eq!(store.list_schedules().await.unwrap().len(), 1);
    // Deleting the space deletes the row.
    let stored = store.space(nightly.id).await.unwrap().unwrap();
    store
        .delete_space_cascade(nightly.id, stored.revision)
        .await
        .unwrap();
    assert_eq!(row(store, &nightly).await, None);
    assert!(store.list_schedules().await.unwrap().is_empty());
}

pub async fn a_firing_moves_the_mark_once<S: Store>(store: &S) {
    let alice = user("alice");
    store.insert_user(&alice).await.unwrap();
    let mut nightly = with_schedule(space("nightly", &alice), Some("* * * * *"), None);
    nightly.kind = SpaceKind::Job;
    store.insert_space(&nightly).await.unwrap();
    let v1 = stored_version(store, &nightly).await;
    let firing = T0 + MINUTE;
    // A firing with a run: the mark, the run and the last firing in one
    // update.
    let first = fired(&v1, firing);
    assert!(
        store
            .fire_schedule(nightly.id, firing, Some(&first), firing + 10)
            .await
            .unwrap()
    );
    let stored = store.run(first.id).await.unwrap().unwrap();
    assert_eq!(stored.scheduled_for, Some(firing));
    assert_eq!(stored.trigger, RunTrigger::Schedule);
    let after = row(store, &nightly).await.unwrap();
    assert_eq!(after.mark, firing);
    assert_eq!(
        (after.last_fired_at, after.last_run_id),
        (Some(firing), Some(first.id))
    );
    // The same firing again, or an earlier one, writes nothing.
    for at in [firing, firing - 1, T0] {
        let second = fired(&v1, at);
        assert!(
            !store
                .fire_schedule(nightly.id, at, Some(&second), firing + 20)
                .await
                .unwrap()
        );
        assert_eq!(store.run(second.id).await.unwrap(), None);
    }
    // A firing without a run moves the mark and keeps the last firing.
    assert!(
        store
            .fire_schedule(nightly.id, firing + MINUTE, None, firing + MINUTE)
            .await
            .unwrap()
    );
    let skipped = row(store, &nightly).await.unwrap();
    assert_eq!(skipped.mark, firing + MINUTE);
    assert_eq!(skipped.last_run_id, Some(first.id));
    // The mark is reset only from the value it was read with.
    assert!(
        !store
            .reset_schedule_mark(nightly.id, firing, T0)
            .await
            .unwrap()
    );
    assert!(
        store
            .reset_schedule_mark(nightly.id, firing + MINUTE, T0)
            .await
            .unwrap()
    );
    assert_eq!(row(store, &nightly).await.unwrap().mark, T0);
    // Without a schedule nothing is dealt with.
    let mut none = store.space(nightly.id).await.unwrap().unwrap();
    none.settings.job = JobSettings::default();
    none.updated_at = T0 + 3 * MINUTE;
    store.update_space(&none).await.unwrap();
    let late = fired(&v1, T0 + 4 * MINUTE);
    assert!(
        !store
            .fire_schedule(nightly.id, T0 + 4 * MINUTE, Some(&late), T0 + 4 * MINUTE)
            .await
            .unwrap()
    );
    assert_eq!(store.run(late.id).await.unwrap(), None);
}
