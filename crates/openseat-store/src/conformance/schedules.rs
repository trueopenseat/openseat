//! Schedules: the row that follows the settings, and the mark that a
//! firing moves once.

use super::runs::run;
use super::{T0, bundle, space, user, version};
use crate::model::{Firing, NEVER, Run, ScheduleRow, Space, SpaceKind, Version};
use crate::repo::Store;
use openseat_types::api::runs::{RunState, RunTrigger};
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

/// The firing at `at` of the schedule with `key`, the next one a minute
/// later.
pub(crate) fn firing(key: &str, at: i64) -> Firing {
    Firing {
        variant: String::new(),
        key: key.to_owned(),
        at,
        next_at: at + MINUTE,
    }
}

const EVERY_MINUTE: &str = "* * * * * UTC";

pub(crate) fn fired(of: &Version, at: i64) -> Run {
    let mut run = run(of, &user("nobody"));
    run.trigger = RunTrigger::Schedule;
    run.requested_by = None;
    run.scheduled_for = Some(at);
    run
}

pub async fn stored_version<S: Store>(store: &S, space: &Space) -> Version {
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
        .set_schedule_paused(nightly.id, "", true, T0 + 4 * MINUTE)
        .await
        .unwrap()
        .unwrap();
    assert!(paused.paused);
    assert_eq!(paused.mark, T0 + 3 * MINUTE);
    write(store, &later, T0 + 5 * MINUTE).await;
    assert!(row(store, &nightly).await.unwrap().paused);
    // Resuming moves the mark to the time of the resume, never back.
    let resumed = store
        .set_schedule_paused(nightly.id, "", false, T0 + 90 * MINUTE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (resumed.mark, resumed.paused, resumed.next_at),
        (T0 + 90 * MINUTE, false, None)
    );
    store
        .set_schedule_paused(nightly.id, "", true, T0 + 91 * MINUTE)
        .await
        .unwrap();
    let resumed = store
        .set_schedule_paused(nightly.id, "", false, T0 + 10 * MINUTE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resumed.mark, T0 + 90 * MINUTE);
    store
        .set_schedule_paused(nightly.id, "", true, T0 + 92 * MINUTE)
        .await
        .unwrap();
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
            .set_schedule_paused(nightly.id, "", true, T0 + 6 * MINUTE)
            .await
            .unwrap(),
        None
    );
    write(store, &later, T0 + 7 * MINUTE).await;
    let again = row(store, &nightly).await.unwrap();
    assert_eq!((again.mark, again.paused), (T0 + 7 * MINUTE, false));
    // A change of the fields at a clock set back does not move the mark
    // back, so changing them there and back starts no firing again.
    let other = with_schedule(nightly.clone(), Some("0 5 * * *"), None);
    write(store, &other, T0 + 6 * MINUTE).await;
    assert_eq!(row(store, &nightly).await.unwrap().mark, T0 + 7 * MINUTE);
    write(store, &later, T0 + 6 * MINUTE + 1).await;
    assert_eq!(row(store, &nightly).await.unwrap().mark, T0 + 7 * MINUTE);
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
            .fire_schedule(
                nightly.id,
                &self::firing(EVERY_MINUTE, firing),
                Some(&first),
                firing + 10
            )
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
                .fire_schedule(
                    nightly.id,
                    &self::firing(EVERY_MINUTE, at),
                    Some(&second),
                    firing + 20
                )
                .await
                .unwrap()
        );
        assert_eq!(store.run(second.id).await.unwrap(), None);
    }
    // A firing without a run moves the mark and keeps the last firing.
    assert!(
        store
            .fire_schedule(
                nightly.id,
                &self::firing(EVERY_MINUTE, firing + MINUTE),
                None,
                firing + MINUTE
            )
            .await
            .unwrap()
    );
    let skipped = row(store, &nightly).await.unwrap();
    assert_eq!(skipped.mark, firing + MINUTE);
    assert_eq!(skipped.next_at, Some(firing + 2 * MINUTE));
    assert_eq!(skipped.last_run_id, Some(first.id));
    // A firing of another key, read before the schedule changed, writes
    // nothing.
    assert!(
        !store
            .fire_schedule(
                nightly.id,
                &self::firing("0 7 * * * UTC", firing + 2 * MINUTE),
                None,
                firing + 2 * MINUTE
            )
            .await
            .unwrap()
    );
    assert_eq!(row(store, &nightly).await.unwrap(), skipped);
    // The mark is reset only from the value it was read with.
    assert!(
        !store
            .reset_schedule_mark(nightly.id, "", firing, T0)
            .await
            .unwrap()
    );
    assert!(
        store
            .reset_schedule_mark(nightly.id, "", firing + MINUTE, T0)
            .await
            .unwrap()
    );
    assert_eq!(row(store, &nightly).await.unwrap().mark, T0);
    // Without a schedule nothing is dealt with.
    // A schedule paused since the look read it starts no run; the firing
    // without a run still moves the mark.
    let at = T0 + 3 * MINUTE;
    store
        .set_schedule_paused(nightly.id, "", true, at - 1)
        .await
        .unwrap();
    let paused = fired(&v1, at);
    assert!(
        !store
            .fire_schedule(
                nightly.id,
                &self::firing(EVERY_MINUTE, at),
                Some(&paused),
                at
            )
            .await
            .unwrap()
    );
    assert_eq!(store.run(paused.id).await.unwrap(), None);
    assert!(
        store
            .fire_schedule(nightly.id, &self::firing(EVERY_MINUTE, at), None, at)
            .await
            .unwrap()
    );
    store
        .set_schedule_paused(nightly.id, "", false, at)
        .await
        .unwrap();
    let mut none = store.space(nightly.id).await.unwrap().unwrap();
    none.settings.job = JobSettings::default();
    none.updated_at = T0 + 3 * MINUTE;
    store.update_space(&none).await.unwrap();
    let late = fired(&v1, T0 + 4 * MINUTE);
    assert!(
        !store
            .fire_schedule(
                nightly.id,
                &self::firing(EVERY_MINUTE, T0 + 4 * MINUTE),
                Some(&late),
                T0 + 4 * MINUTE
            )
            .await
            .unwrap()
    );
    assert_eq!(store.run(late.id).await.unwrap(), None);
}

/// [5.2d1, C124(3)] A scheduled firing passes the gate of a requested
/// run in its own update: a firing that the gate refuses stores no run
/// and moves no mark; one that is dealt with already says so.
pub async fn a_firing_passes_the_gate<S: Store>(store: &S) {
    use crate::model::{Admitted, RunGate};
    use openseat_types::settings::Concurrency;
    let alice = user("alice");
    store.insert_user(&alice).await.unwrap();
    let mut nightly = with_schedule(space("nightly", &alice), Some("* * * * *"), None);
    nightly.kind = SpaceKind::Job;
    store.insert_space(&nightly).await.unwrap();
    let v1 = stored_version(store, &nightly).await;
    let skip = RunGate {
        concurrency: Concurrency::Skip,
        queue: 2,
    };
    let at = T0 + MINUTE;
    let first = fired(&v1, at);
    assert_eq!(
        store
            .fire_run(nightly.id, &firing(EVERY_MINUTE, at), &first, skip, at + 10)
            .await
            .unwrap(),
        Some(Admitted::Yes)
    );
    let after = row(store, &nightly).await.unwrap();
    assert_eq!(
        (after.mark, after.last_fired_at, after.last_run_id),
        (at, Some(at), Some(first.id))
    );
    assert_eq!(store.run(first.id).await.unwrap(), Some(first.clone()));
    // The next firing while the first run is not over: refused by the
    // gate, and neither the run nor the mark is written.
    let next = at + MINUTE;
    let second = fired(&v1, next);
    assert_eq!(
        store
            .fire_run(
                nightly.id,
                &firing(EVERY_MINUTE, next),
                &second,
                skip,
                next + 10
            )
            .await
            .unwrap(),
        Some(Admitted::AlreadyActive(first.id, RunState::Queued))
    );
    assert_eq!(store.run(second.id).await.unwrap(), None);
    assert_eq!(row(store, &nightly).await.unwrap(), after);
    // With `allow` it is admitted; the same firing again is dealt with.
    let allow = RunGate {
        concurrency: Concurrency::Allow,
        queue: 2,
    };
    assert_eq!(
        store
            .fire_run(
                nightly.id,
                &firing(EVERY_MINUTE, next),
                &second,
                allow,
                next + 10
            )
            .await
            .unwrap(),
        Some(Admitted::Yes)
    );
    let third = fired(&v1, next);
    assert_eq!(
        store
            .fire_run(
                nightly.id,
                &firing(EVERY_MINUTE, next),
                &third,
                RunGate { queue: 9, ..allow },
                next + 20
            )
            .await
            .unwrap(),
        None
    );
    assert_eq!(store.run(third.id).await.unwrap(), None);
    // A full queue refuses a firing as it refuses a request.
    let later = next + MINUTE;
    let fourth = fired(&v1, later);
    assert_eq!(
        store
            .fire_run(
                nightly.id,
                &firing(EVERY_MINUTE, later),
                &fourth,
                allow,
                later + 10
            )
            .await
            .unwrap(),
        Some(Admitted::QueueFull(2))
    );
    assert_eq!(row(store, &nightly).await.unwrap().mark, next);
}

pub async fn a_look_reads_only_the_schedules_that_are_due<S: Store>(store: &S) {
    let alice = user("alice");
    store.insert_user(&alice).await.unwrap();
    let mut nightly = with_schedule(space("nightly", &alice), Some("0 2 * * *"), None);
    nightly.kind = SpaceKind::Job;
    store.insert_space(&nightly).await.unwrap();
    let mut hourly = with_schedule(space("hourly", &alice), Some("0 * * * *"), None);
    hourly.kind = SpaceKind::Job;
    store.insert_space(&hourly).await.unwrap();
    let ids = |rows: Vec<ScheduleRow>| rows.into_iter().map(|r| r.space_id).collect::<Vec<_>>();
    let mut both = vec![nightly.id, hourly.id];
    both.sort();
    // Not worked out yet: both are read.
    let due = store.due_schedules(T0, T0 + 60 * MINUTE).await.unwrap();
    assert!(due.iter().all(|r| r.next_at.is_none()));
    assert_eq!(ids(due), both);
    // Worked out from the revision read; a stale revision writes nothing.
    let read = row(store, &nightly).await.unwrap();
    assert!(
        !store
            .set_schedule_next(nightly.id, "", read.revision - 1, T0 + 120 * MINUTE)
            .await
            .unwrap()
    );
    assert!(
        store
            .set_schedule_next(nightly.id, "", read.revision, T0 + 120 * MINUTE)
            .await
            .unwrap()
    );
    let hourly_row = row(store, &hourly).await.unwrap();
    assert!(
        store
            .set_schedule_next(hourly.id, "", hourly_row.revision, NEVER)
            .await
            .unwrap()
    );
    let after = row(store, &nightly).await.unwrap();
    assert_eq!(after.next_at, Some(T0 + 120 * MINUTE));
    assert_eq!(after.revision, read.revision);
    // Nothing is due before the next firing; at it, only that one.
    assert!(
        store
            .due_schedules(T0 + 119 * MINUTE, T0 + 179 * MINUTE)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        ids(store
            .due_schedules(T0 + 120 * MINUTE, T0 + 180 * MINUTE)
            .await
            .unwrap()),
        [nightly.id]
    );
    // A mark ahead of `mark_above` is read whatever `next_at` says.
    assert_eq!(ids(store.due_schedules(T0, T0 - 1).await.unwrap()), both);
    // Forgetting makes every one to be worked out again.
    store.forget_schedule_nexts().await.unwrap();
    let due = store.due_schedules(T0, T0 + 60 * MINUTE).await.unwrap();
    assert!(due.iter().all(|r| r.next_at.is_none()));
    assert_eq!(ids(due), both);
    // A change of the fields makes it to be worked out again.
    let changed = with_schedule(nightly.clone(), Some("0 3 * * *"), None);
    write(store, &changed, T0 + MINUTE).await;
    assert_eq!(row(store, &nightly).await.unwrap().next_at, None);
}

/// Variants of `space` (stage 3d): each name with its schedule, or none.
fn with_variants(mut space: Space, variants: &[(&str, Option<&str>)]) -> Space {
    space.settings.variants = variants
        .iter()
        .map(|(name, fields)| {
            let settings = match fields {
                Some(fields) => serde_json::json!({ "schedule": fields }),
                None => serde_json::json!({}),
            };
            (
                serde_json::from_value(serde_json::json!(name)).unwrap(),
                serde_json::from_value(settings).unwrap(),
            )
        })
        .collect();
    space
}

pub async fn each_variant_has_a_schedule_of_its_own<S: Store>(store: &S) {
    let alice = user("alice");
    store.insert_user(&alice).await.unwrap();
    let mut report = with_schedule(space("report", &alice), Some("0 2 * * *"), None);
    report.kind = SpaceKind::Job;
    let report = with_variants(
        report,
        &[
            ("apac", Some("0 6 * * 1")),
            ("emea", None),
            ("amer", Some("0 7 * * *")),
        ],
    );
    store.insert_space(&report).await.unwrap();
    let variant_row =
        |name: &'static str| async move { store.variant_schedule(report.id, name).await.unwrap() };
    // One row for the default and one per variant with a schedule.
    let rows = store.space_schedules(report.id).await.unwrap();
    let names: Vec<&str> = rows.iter().map(|r| r.variant.as_str()).collect();
    assert_eq!(names, ["", "amer", "apac"]);
    assert!(rows.iter().all(|r| r.mark == T0 && !r.paused));
    assert_eq!(rows[2].key, "0 6 * * 1 UTC");
    assert_eq!(variant_row("emea").await, None);
    assert_eq!(store.list_schedules().await.unwrap().len(), 3);
    assert_eq!(row(store, &report).await.unwrap().variant, "");
    // A variant's schedule changed moves its mark only.
    let changed = with_variants(
        report.clone(),
        &[
            ("apac", Some("0 8 * * 1")),
            ("emea", None),
            ("amer", Some("0 7 * * *")),
        ],
    );
    write(store, &changed, T0 + MINUTE).await;
    assert_eq!(variant_row("apac").await.unwrap().mark, T0 + MINUTE);
    assert_eq!(variant_row("amer").await.unwrap().mark, T0);
    assert_eq!(row(store, &report).await.unwrap().mark, T0);
    // Pausing a variant's schedule pauses it alone.
    let paused = store
        .set_schedule_paused(report.id, "apac", true, T0 + 2 * MINUTE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((paused.variant.as_str(), paused.paused), ("apac", true));
    assert!(!row(store, &report).await.unwrap().paused);
    assert!(!variant_row("amer").await.unwrap().paused);
    assert_eq!(
        store
            .set_schedule_paused(report.id, "emea", true, T0 + 2 * MINUTE)
            .await
            .unwrap(),
        None
    );
    // A firing of a variant moves that variant's mark only, and its run
    // is the last firing of that variant.
    let v1 = stored_version(store, &report).await;
    let at = T0 + 60 * MINUTE;
    let mut of_amer = fired(&v1, at);
    of_amer.variant = "amer".to_owned();
    let amer_firing = Firing {
        variant: "amer".to_owned(),
        ..firing("0 7 * * * UTC", at)
    };
    assert!(
        store
            .fire_schedule(report.id, &amer_firing, Some(&of_amer), at)
            .await
            .unwrap()
    );
    let amer = variant_row("amer").await.unwrap();
    assert_eq!((amer.mark, amer.last_run_id), (at, Some(of_amer.id)));
    assert_eq!(row(store, &report).await.unwrap().mark, T0);
    assert_eq!(
        store.run(of_amer.id).await.unwrap().unwrap().variant,
        "amer"
    );
    // The same firing for the default, or with the default's key for the
    // variant, writes nothing.
    assert!(
        !store
            .fire_schedule(report.id, &firing("0 7 * * * UTC", at), None, at)
            .await
            .unwrap()
    );
    assert!(
        !store
            .fire_schedule(
                report.id,
                &Firing {
                    variant: "amer".to_owned(),
                    ..firing("0 2 * * * UTC", at + MINUTE)
                },
                None,
                at
            )
            .await
            .unwrap()
    );
    // `next_at` and the reset of a mark are per variant.
    let read = variant_row("amer").await.unwrap();
    let default = row(store, &report).await.unwrap();
    assert!(
        store
            .set_schedule_next(report.id, "", default.revision, T0 + 120 * MINUTE)
            .await
            .unwrap()
    );
    assert_eq!(variant_row("amer").await.unwrap(), read);
    assert!(
        store
            .set_schedule_next(report.id, "amer", read.revision, NEVER)
            .await
            .unwrap()
    );
    assert_eq!(variant_row("amer").await.unwrap().next_at, Some(NEVER));
    assert!(
        !store
            .reset_schedule_mark(report.id, "", at, T0 + 2 * MINUTE)
            .await
            .unwrap()
    );
    assert!(
        store
            .reset_schedule_mark(report.id, "amer", at, T0 + 2 * MINUTE)
            .await
            .unwrap()
    );
    assert_eq!(variant_row("amer").await.unwrap().mark, T0 + 2 * MINUTE);
    // A variant that leaves the settings, or loses its schedule, loses its
    // row; one that comes back starts afresh, not paused.
    let fewer = with_variants(report.clone(), &[("emea", None), ("amer", None)]);
    write(store, &fewer, T0 + 3 * MINUTE).await;
    let rows = store.space_schedules(report.id).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].variant, "");
    write(store, &changed, T0 + 4 * MINUTE).await;
    let back = variant_row("apac").await.unwrap();
    assert_eq!((back.mark, back.paused), (T0 + 4 * MINUTE, false));
    // Deleting the space deletes every row.
    let stored = store.space(report.id).await.unwrap().unwrap();
    store
        .delete_space_cascade(report.id, stored.revision)
        .await
        .unwrap();
    assert!(store.space_schedules(report.id).await.unwrap().is_empty());
}
