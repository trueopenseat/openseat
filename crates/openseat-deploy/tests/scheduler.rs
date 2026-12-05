//! Schedules: firings started on time and once, missed firings, the clock
//! moving either way, `concurrency`, pausing, and what a deployment or a
//! rollback does to a schedule. The clock is the fake one, moved by hand:
//! `advance` is time passing, `move_wall` a clock that is set.

mod common;

use common::*;
use openseat_deploy::{DeployConfig, RunLimits};
use openseat_exec::fake::RunBehaviour;
use openseat_store::model::{Run, Space};
use openseat_store::repo::{RunRepo, ScheduleRepo, SpaceRepo};
use openseat_types::api::runs::{RunState, RunTrigger};
use openseat_types::api::schedules::{ScheduleState, SetSchedule};
use openseat_types::api::{Phase, Timestamp};
use openseat_types::error::ErrorCode;
use openseat_types::id::{RunId, SpaceId};
use openseat_types::schedule::Missed;
use openseat_types::spec::RunEnd;
use std::time::Duration;

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;

fn ms(text: &str) -> i64 {
    text.parse::<Timestamp>().unwrap().as_millis()
}

/// Sets the wall clock to `at`, as an operator or NTP would.
fn set_wall(hub: &Hub, at: i64) {
    hub.clock.move_wall(at - hub.now());
}

/// Lets time pass to `at` without the scheduler looking.
fn pass_to(hub: &Hub, at: i64) {
    let by = at - hub.now();
    assert!(by >= 0, "time does not go back");
    hub.clock
        .advance(Duration::from_millis(u64::try_from(by).unwrap()));
}

fn job_project(name: &str, more: &str) -> String {
    format!("schema_version = 1\n\n[space]\nname = \"{name}\"\ntype = \"script-bash\"\n\n{more}")
}

/// A deployed `script-bash` space with this `[job]` table.
async fn script(hub: &Hub, name: &str, job: &str) -> Space {
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space(&name.parse().unwrap(), "script-bash", None, None, hub.user)
        .await
        .unwrap()
        .0;
    deploy(hub, space.id, name, job).await;
    hub.reload(space.id).await
}

async fn deploy(
    hub: &Hub,
    space: SpaceId,
    name: &str,
    job: &str,
) -> openseat_store::model::Deployment {
    let project = job_project(name, &format!("[job]\n{job}"));
    hub.deploy(
        space,
        &[("openseat.toml", &project), ("main.sh", "echo hello\n")],
    )
    .await
}

async fn runs(hub: &Hub, space: SpaceId) -> Vec<Run> {
    hub.store.list_runs(space, None, 100).await.unwrap()
}

async fn ended(hub: &Hub, id: RunId) -> Run {
    for _ in 0..4000 {
        let run = hub.deployer.run(id).await.unwrap();
        if run.state.is_terminal() {
            return run;
        }
        hub.clock.advance(Duration::from_millis(500));
        hub.breathe().await;
    }
    panic!("run {id} did not end");
}

async fn tick(hub: &Hub) -> openseat_deploy::TickReport {
    hub.deployer.tick_schedules().await.unwrap()
}

/// The `schedule.firings_missed` events, as (count, reason).
fn missed_events(hub: &Hub) -> Vec<(u64, String)> {
    hub.events
        .all()
        .into_iter()
        .filter(|e| e.kind == "schedule.firings_missed")
        .map(|e| {
            (
                e.detail["count"].as_u64().unwrap(),
                e.detail["reason"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_firing_starts_one_run_with_the_trigger_schedule() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T05:50:00Z"));
    let space = script(
        &hub,
        "sales-report",
        "schedule = \"0 7 * * 1-5\"\ntimezone = \"Europe/Warsaw\"\n",
    )
    .await;
    let shown = hub.deployer.schedule_of(space.id).await.unwrap();
    assert_eq!(shown.state, ScheduleState::Active);
    assert_eq!(shown.timezone, "Europe/Warsaw");
    assert_eq!(shown.next.len(), 5);
    assert_eq!(shown.next[0], "2026-12-01T07:00:00+01:00");
    assert_eq!(shown.last, None);
    assert!(tick(&hub).await.started.is_empty());
    // 07:00 in Warsaw is 06:00Z; a look a few seconds later starts it.
    pass_to(&hub, ms("2026-12-01T06:00:03Z"));
    let report = tick(&hub).await;
    assert_eq!(report.started.len(), 1);
    let run = hub.deployer.run(report.started[0]).await.unwrap();
    assert_eq!(run.trigger, RunTrigger::Schedule);
    assert_eq!(run.scheduled_for, Some(ms("2026-12-01T06:00:00Z")));
    assert_eq!(run.requested_by, None);
    assert_eq!(run.version_id, space.active_version_id.unwrap());
    // Later looks start nothing more for that firing.
    for _ in 0..3 {
        hub.clock.advance(Duration::from_secs(1));
        assert!(tick(&hub).await.started.is_empty());
    }
    assert_eq!(ended(&hub, run.id).await.state, RunState::Succeeded);
    assert_eq!(runs(&hub, space.id).await.len(), 1);
    let shown = hub.deployer.schedule_of(space.id).await.unwrap();
    let last = shown.last.unwrap();
    assert_eq!(last.scheduled_for, "2026-12-01T07:00:00+01:00");
    assert_eq!(last.run_id, run.id);
    assert_eq!(shown.next[0], "2026-12-02T07:00:00+01:00");
    assert!(missed_events(&hub).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_scheduler_task_starts_a_firing_by_itself() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T05:59:00Z"));
    let space = script(&hub, "nightly", "schedule = \"0 6 * * *\"\n").await;
    hub.deployer.start_scheduler();
    hub.breathe().await;
    assert!(runs(&hub, space.id).await.is_empty());
    for _ in 0..70 {
        hub.clock.advance(Duration::from_secs(1));
        hub.breathe().await;
    }
    hub.until("the scheduled run", || async {
        !runs(&hub, space.id).await.is_empty()
    })
    .await;
    let all = runs(&hub, space.id).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].scheduled_for, Some(ms("2026-12-01T06:00:00Z")));
    assert!(all[0].created_at - ms("2026-12-01T06:00:00Z") <= 10_000);
    hub.deployer.release_runs();
}

/// The Hub is stopped across three firings of an hourly schedule and
/// started again: a new process on the same host.
async fn stopped_across_three(missed: &str) -> (Hub, Space) {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T06:50:00Z"));
    let space = script(
        &hub,
        "hourly",
        &format!("schedule = \"0 * * * *\"\nmissed = \"{missed}\"\n"),
    )
    .await;
    tick(&hub).await;
    hub.deployer.release_runs();
    let host = hub.host.clone();
    drop(hub);
    // Stopped from 06:50 to 09:10: 07:00, 08:00 and 09:00 pass.
    host.clock.advance(Duration::from_millis(
        u64::try_from(2 * HOUR + 20 * MINUTE).unwrap(),
    ));
    let hub = Hub::on(host, config());
    hub.deployer.resume_runs().await.unwrap();
    hub.deployer.start_runner();
    (hub, space)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_stopped_across_three_firings_with_skip_starts_nothing() {
    let (hub, space) = stopped_across_three("skip").await;
    let report = tick(&hub).await;
    assert!(report.started.is_empty());
    assert_eq!(report.missed, 3);
    assert!(runs(&hub, space.id).await.is_empty());
    assert_eq!(missed_events(&hub), [(3, "late".to_owned())]);
    // The next firing is on time again.
    pass_to(&hub, ms("2026-12-01T10:00:01Z"));
    assert_eq!(tick(&hub).await.started.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_stopped_across_three_firings_with_run_once_starts_the_latest() {
    let (hub, space) = stopped_across_three("run_once").await;
    let report = tick(&hub).await;
    assert_eq!(report.started.len(), 1);
    assert_eq!(report.missed, 2);
    let all = runs(&hub, space.id).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].scheduled_for, Some(ms("2026-12-01T09:00:00Z")));
    assert_eq!(missed_events(&hub), [(2, "late".to_owned())]);
    assert!(tick(&hub).await.started.is_empty());
}

/// The clock is set forward across three firings while the Hub runs.
async fn clock_forward_across_three(missed: &str) -> (Hub, Space) {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T06:50:00Z"));
    let space = script(
        &hub,
        "hourly",
        &format!("schedule = \"0 * * * *\"\nmissed = \"{missed}\"\n"),
    )
    .await;
    tick(&hub).await;
    set_wall(&hub, ms("2026-12-01T09:10:00Z"));
    (hub, space)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clock_set_forward_across_three_firings_is_the_same_case() {
    let (hub, space) = clock_forward_across_three("skip").await;
    let report = tick(&hub).await;
    assert!(report.started.is_empty());
    assert_eq!(missed_events(&hub), [(3, "late".to_owned())]);
    assert!(runs(&hub, space.id).await.is_empty());

    let (hub, space) = clock_forward_across_three("run_once").await;
    let report = tick(&hub).await;
    assert_eq!(report.started.len(), 1);
    let all = runs(&hub, space.id).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].scheduled_for, Some(ms("2026-12-01T09:00:00Z")));
    assert_eq!(missed_events(&hub), [(2, "late".to_owned())]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hub_killed_after_starting_a_firing_does_not_start_it_again() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T06:59:00Z"));
    let space = script(&hub, "nightly", "schedule = \"0 7 * * *\"\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    pass_to(&hub, ms("2026-12-01T07:00:02Z"));
    let started = tick(&hub).await.started;
    assert_eq!(started.len(), 1);
    // Killed right after the update: nothing else of this process runs.
    hub.deployer.release_runs();
    let host = hub.host.clone();
    drop(hub);
    let hub = Hub::on(host, config());
    hub.deployer.resume_runs().await.unwrap();
    for _ in 0..3 {
        assert!(tick(&hub).await.started.is_empty());
        hub.clock.advance(Duration::from_secs(1));
    }
    let all = runs(&hub, space.id).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].id, started[0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_schedulers_on_one_store_start_a_firing_once() {
    let first = Hub::new().await;
    set_wall(&first, ms("2026-12-01T06:59:00Z"));
    let space = script(
        &first,
        "nightly",
        "schedule = \"0 7 * * *\"\nconcurrency = \"allow\"\n",
    )
    .await;
    first.fake.set_run_behaviour(RunBehaviour::Hangs);
    // A second process on the same database, as two Hubs would be.
    let second = Hub::on(first.host.clone(), config());
    pass_to(&first, ms("2026-12-01T07:00:01Z"));
    for _ in 0..5 {
        let (a, b) = tokio::join!(
            first.deployer.tick_schedules(),
            second.deployer.tick_schedules()
        );
        let started = a.unwrap().started.len() + b.unwrap().started.len();
        assert!(started <= 1);
    }
    let all = runs(&first, space.id).await;
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all[0].scheduled_for, Some(ms("2026-12-01T07:00:00Z")));
    first.deployer.release_runs();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clock_set_back_across_a_firing_whose_run_was_deleted_starts_nothing() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T06:59:00Z"));
    let space = script(&hub, "nightly", "schedule = \"0 7 * * *\"\n").await;
    pass_to(&hub, ms("2026-12-01T07:00:02Z"));
    let started = tick(&hub).await.started;
    assert_eq!(started.len(), 1);
    ended(&hub, started[0]).await;
    // Retention deletes the run's record.
    let pruned = hub.store.prune_runs(space.id, 0, hub.now()).await.unwrap();
    assert_eq!(pruned, started);
    assert!(runs(&hub, space.id).await.is_empty());
    // The clock is set back ten minutes, and time passes over 07:00 again.
    hub.clock.move_wall(-10 * MINUTE);
    for _ in 0..15 {
        hub.clock.advance(Duration::from_secs(60));
        assert!(tick(&hub).await.started.is_empty());
    }
    assert!(runs(&hub, space.id).await.is_empty());
    assert!(missed_events(&hub).is_empty());
    assert!(hub.events.last("schedule.clock_reset").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mark_two_hours_ahead_of_the_clock_is_reset_and_the_next_firing_starts() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T06:55:00Z"));
    let space = script(&hub, "nightly", "schedule = \"*/10 * * * *\"\n").await;
    // The clock was two hours ahead when the mark was written.
    hub.clock.move_wall(2 * HOUR);
    tick(&hub).await;
    let mark = hub.store.schedule(space.id).await.unwrap().unwrap().mark;
    assert_eq!(mark, ms("2026-12-01T08:50:00Z"));
    hub.clock.move_wall(-2 * HOUR);
    let before = runs(&hub, space.id).await.len();
    let report = tick(&hub).await;
    assert_eq!(report.reset, 1);
    let reset = hub.events.last("schedule.clock_reset").unwrap();
    assert_eq!(reset.space_id, Some(space.id));
    assert_eq!(
        hub.store.schedule(space.id).await.unwrap().unwrap().mark,
        hub.now()
    );
    // The next firing after now, 07:00, starts.
    pass_to(&hub, ms("2026-12-01T07:00:01Z"));
    let started = tick(&hub).await.started;
    assert_eq!(started.len(), 1);
    let run = hub.deployer.run(started[0]).await.unwrap();
    assert_eq!(run.scheduled_for, Some(ms("2026-12-01T07:00:00Z")));
    assert_eq!(runs(&hub, space.id).await.len(), before + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrency_skip_refuses_a_firing_with_an_event_and_no_run() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T06:59:00Z"));
    let space = script(&hub, "nightly", "schedule = \"0 7 * * *\"\n").await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let going = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    pass_to(&hub, ms("2026-12-01T07:00:01Z"));
    let report = tick(&hub).await;
    assert!(report.started.is_empty());
    assert_eq!(report.refused, 1);
    let all = runs(&hub, space.id).await;
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].id, going.id);
    let refused = hub.events.last("schedule.firing_refused").unwrap();
    assert_eq!(refused.reason, Some(ErrorCode::RunAlreadyActive));
    // The mark moved: the firing is not tried again.
    assert_eq!(tick(&hub).await.refused, 0);
    assert_eq!(hub.events.kinds("schedule.firing_refused").len(), 1);
    hub.until("the run to run", || async {
        hub.fake.running_runs().contains(&going.id)
    })
    .await;
    assert!(hub.fake.end_run(going.id, RunEnd::Success, Some(0)));
    ended(&hub, going.id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrency_queue_queues_a_firing_until_the_queue_is_full() {
    let hub = Hub::with(DeployConfig {
        runs: RunLimits {
            queue: 1,
            ..RunLimits::default()
        },
        ..config()
    })
    .await;
    set_wall(&hub, ms("2026-12-01T06:59:00Z"));
    let space = script(
        &hub,
        "nightly",
        "schedule = \"0 7,8 * * *\"\nconcurrency = \"queue\"\n",
    )
    .await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    let first = hub
        .deployer
        .request_run(space.id, Some(hub.user))
        .await
        .unwrap();
    hub.until("the first run to run", || async {
        hub.fake.running_runs().contains(&first.id)
    })
    .await;
    pass_to(&hub, ms("2026-12-01T07:00:01Z"));
    let started = tick(&hub).await.started;
    assert_eq!(started.len(), 1);
    let queued = hub.deployer.run(started[0]).await.unwrap();
    assert_eq!(queued.state, RunState::Queued);
    // The queue (one run) is full at the next firing.
    pass_to(&hub, ms("2026-12-01T08:00:01Z"));
    let report = tick(&hub).await;
    assert!(report.started.is_empty());
    let refused = hub.events.last("schedule.firing_refused").unwrap();
    assert_eq!(refused.reason, Some(ErrorCode::RunQueueFull));
    // The queued run starts after the first.
    hub.fake.end_run(first.id, RunEnd::Success, Some(0));
    ended(&hub, first.id).await;
    hub.until("the queued run to run", || async {
        hub.fake.running_runs().contains(&queued.id)
    })
    .await;
    assert_eq!(runs(&hub, space.id).await.len(), 2);
    hub.fake.end_run(queued.id, RunEnd::Success, Some(0));
    ended(&hub, queued.id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_scheduled_run_is_retried_as_a_retry_without_a_firing() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T06:59:00Z"));
    let space = script(&hub, "nightly", "schedule = \"0 7 * * *\"\nretries = 1\n").await;
    hub.fake.push_run_behaviour(RunBehaviour::fails(3));
    pass_to(&hub, ms("2026-12-01T07:00:01Z"));
    let started = tick(&hub).await.started;
    let first = ended(&hub, started[0]).await;
    assert_eq!(first.state, RunState::Failed, "{first:?}");
    hub.until("the retry to be stored", || async {
        runs(&hub, space.id).await.len() == 2
    })
    .await;
    let all = runs(&hub, space.id).await;
    let retry = &all[0];
    assert_eq!(retry.trigger, RunTrigger::Retry);
    assert_eq!(retry.retry_of, Some(started[0]));
    assert_eq!(retry.scheduled_for, None);
    assert_eq!(all[1].scheduled_for, Some(ms("2026-12-01T07:00:00Z")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paused_schedule_fires_nothing_and_makes_nothing_up_after_resuming() {
    for missed in [Missed::Skip, Missed::RunOnce] {
        let hub = Hub::new().await;
        set_wall(&hub, ms("2026-12-01T06:50:00Z"));
        let space = script(
            &hub,
            "hourly",
            &format!(
                "schedule = \"0 * * * *\"\nmissed = \"{}\"\n",
                missed.as_str()
            ),
        )
        .await;
        let shown = hub
            .deployer
            .pause_schedule(space.id, hub.user, true)
            .await
            .unwrap();
        assert_eq!(shown.state, ScheduleState::Paused);
        for hour in ["07", "08", "09"] {
            pass_to(&hub, ms(&format!("2026-12-01T{hour}:00:01Z")));
            assert!(tick(&hub).await.started.is_empty());
        }
        pass_to(&hub, ms("2026-12-01T09:30:00Z"));
        let shown = hub
            .deployer
            .pause_schedule(space.id, hub.user, false)
            .await
            .unwrap();
        assert_eq!(shown.state, ScheduleState::Active);
        let report = tick(&hub).await;
        assert!(report.started.is_empty(), "{missed:?}");
        assert!(runs(&hub, space.id).await.is_empty());
        // Firings while paused leave no event.
        assert!(missed_events(&hub).is_empty());
        // A deployment does not change `paused`, and the next firing
        // after resuming starts.
        pass_to(&hub, ms("2026-12-01T10:00:01Z"));
        assert_eq!(tick(&hub).await.started.len(), 1);
        // Pausing and resuming are recorded with who did it; asking for
        // the state the schedule is in records nothing.
        hub.deployer
            .pause_schedule(space.id, hub.user, false)
            .await
            .unwrap();
        let recorded: Vec<_> = hub
            .events
            .all()
            .into_iter()
            .filter(|e| e.kind == "schedule.paused" || e.kind == "schedule.resumed")
            .map(|e| (e.kind, e.actor_id))
            .collect();
        assert_eq!(
            recorded,
            [
                ("schedule.paused".to_owned(), Some(hub.user)),
                ("schedule.resumed".to_owned(), Some(hub.user)),
            ]
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_keeps_a_pause() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T06:50:00Z"));
    let space = script(&hub, "hourly", "schedule = \"0 * * * *\"\n").await;
    hub.deployer
        .pause_schedule(space.id, hub.user, true)
        .await
        .unwrap();
    deploy(&hub, space.id, "hourly", "schedule = \"0 * * * *\"\n").await;
    assert_eq!(
        hub.deployer.schedule_of(space.id).await.unwrap().state,
        ScheduleState::Paused
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_schedule_without_an_active_version_waits_and_starts_no_earlier_firing() {
    let hub = Hub::new().await;
    hub.deployer.start_runner();
    set_wall(&hub, ms("2026-12-01T06:50:00Z"));
    let space = hub
        .deployer
        .ensure_space(
            &"nightly".parse().unwrap(),
            "script-bash",
            None,
            None,
            hub.user,
        )
        .await
        .unwrap()
        .0;
    let shown = hub
        .deployer
        .set_schedule(
            space.id,
            hub.user,
            &SetSchedule {
                schedule: "0 * * * *".into(),
                timezone: None,
                missed: Some(Missed::RunOnce),
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(shown.state, ScheduleState::Waiting);
    pass_to(&hub, ms("2026-12-01T07:00:01Z"));
    assert!(tick(&hub).await.started.is_empty());
    assert_eq!(missed_events(&hub), [(1, "no_version".to_owned())]);
    pass_to(&hub, ms("2026-12-01T07:30:00Z"));
    // The first deployment brings the project file's schedule, the same.
    deploy(
        &hub,
        space.id,
        "nightly",
        "schedule = \"0 * * * *\"\nmissed = \"run_once\"\n",
    )
    .await;
    assert_eq!(
        hub.deployer.schedule_of(space.id).await.unwrap().state,
        ScheduleState::Active
    );
    assert!(tick(&hub).await.started.is_empty());
    assert!(runs(&hub, space.id).await.is_empty());
    pass_to(&hub, ms("2026-12-01T08:00:01Z"));
    let started = tick(&hub).await.started;
    assert_eq!(started.len(), 1);
    assert_eq!(
        hub.deployer.run(started[0]).await.unwrap().scheduled_for,
        Some(ms("2026-12-01T08:00:00Z"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_or_rollback_that_changes_the_schedule_says_so() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T06:00:00Z"));
    let space = script(&hub, "nightly", "schedule = \"0 7 * * *\"\n").await;
    let changed = hub.events.kinds("schedule.changed");
    assert_eq!(changed.len(), 1, "the first deployment sets it");
    let mark = hub.store.schedule(space.id).await.unwrap().unwrap().mark;

    // The same schedule: no event, and the mark stays.
    hub.clock.advance(Duration::from_secs(60));
    let same = deploy(&hub, space.id, "nightly", "schedule = \"0  7 * * *\"\n").await;
    assert_eq!(hub.events.kinds("schedule.changed").len(), 1);
    assert!(
        !hub.log_lines(same.id)
            .iter()
            .any(|l| l.contains("schedule"))
    );
    assert_eq!(
        hub.store.schedule(space.id).await.unwrap().unwrap().mark,
        mark
    );

    // No schedule in the project file: a line in the log and the event.
    hub.clock.advance(Duration::from_secs(60));
    let removed = deploy(&hub, space.id, "nightly", "").await;
    let lines = hub.log_lines(removed.id);
    assert!(
        lines
            .iter()
            .any(|l| l.contains("removes the schedule") && l.contains("0 7 * * *")),
        "{lines:?}"
    );
    let event = hub.events.last("schedule.changed").unwrap();
    assert_eq!(event.actor_id, Some(hub.user));
    assert_eq!(event.detail["old"]["schedule"], "0 7 * * *");
    assert!(event.detail["new"].is_null());
    assert_eq!(event.detail["by"], "deployment");
    assert!(hub.store.schedule(space.id).await.unwrap().is_none());

    // A rollback to the version with the schedule brings it back.
    let change = hub
        .deployer
        .activate_version(space.id, hub.user, 1, false)
        .await
        .unwrap();
    hub.succeeded(&change).await;
    let event = hub.events.last("schedule.changed").unwrap();
    assert_eq!(event.detail["by"], "rollback");
    assert_eq!(event.detail["new"]["schedule"], "0 7 * * *");
    assert!(hub.store.schedule(space.id).await.unwrap().is_some());
    assert_eq!(hub.events.kinds("schedule.changed").len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_schedule_that_breaks_a_rule_fails_the_deployment() {
    let hub = Hub::new().await;
    let space = script(&hub, "nightly", "").await;
    for (job, code) in [
        ("schedule = \"0 7 * * * *\"\n", ErrorCode::ScheduleInvalid),
        ("schedule = \"0 24 * * *\"\n", ErrorCode::ScheduleInvalid),
        (
            "schedule = \"0 7 * * *\"\ntimezone = \"Mars/Olympus\"\n",
            ErrorCode::ScheduleInvalid,
        ),
        ("schedule = \"* * * * *\"\n", ErrorCode::ScheduleTooFrequent),
    ] {
        let project = job_project("nightly", &format!("[job]\n{job}"));
        let begun = hub
            .begin(
                space.id,
                &[("openseat.toml", &project), ("main.sh", "echo\n")],
            )
            .await;
        let ended = hub.finish(begun.id).await;
        hub.assert_failed(&ended, code, Phase::Plan).await;
    }
    deploy(&hub, space.id, "nightly", "schedule = \"*/7 * * * *\"\n").await;

    // A service cannot have one.
    let service = hub.space("api").await;
    let project = "schema_version = 1\n[space]\nname = \"api\"\ntype = \"fastapi\"\n\
                   [job]\nschedule = \"0 7 * * *\"\n";
    let begun = hub
        .begin(service.id, &fastapi_files(project, "app = None\n"))
        .await;
    let ended = hub.finish(begun.id).await;
    hub.assert_failed(&ended, ErrorCode::ScheduleNotJob, Phase::Plan)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_api_sets_clears_and_refuses_schedules() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-11-30T12:00:00Z"));
    let space = script(&hub, "sales-report", "").await;
    let set = |schedule: &str, timezone: Option<&str>| SetSchedule {
        schedule: schedule.into(),
        timezone: timezone.map(str::to_owned),
        missed: None,
    };
    assert_eq!(
        hub.deployer.schedule_of(space.id).await.unwrap_err().code,
        ErrorCode::ScheduleNotSet
    );
    assert_eq!(
        hub.deployer
            .clear_schedule(space.id, hub.user, None)
            .await
            .unwrap_err()
            .code,
        ErrorCode::ScheduleNotSet
    );
    assert_eq!(
        hub.deployer
            .pause_schedule(space.id, hub.user, true)
            .await
            .unwrap_err()
            .code,
        ErrorCode::ScheduleNotSet
    );
    let shown = hub
        .deployer
        .set_schedule(
            space.id,
            hub.user,
            &set("0 7 * * 1-5", Some("europe/warsaw")),
            None,
        )
        .await
        .unwrap();
    assert_eq!(shown.timezone, "Europe/Warsaw");
    assert_eq!(
        shown.next,
        [
            "2026-12-01T07:00:00+01:00",
            "2026-12-02T07:00:00+01:00",
            "2026-12-03T07:00:00+01:00",
            "2026-12-04T07:00:00+01:00",
            "2026-12-07T07:00:00+01:00",
        ]
    );
    assert_eq!(
        hub.reload(space.id).await.settings.job.timezone.as_deref(),
        Some("Europe/Warsaw")
    );
    for (bad, code) in [
        (set("0 7 * * * *", None), ErrorCode::ScheduleInvalid),
        (set("0 7 32 * *", None), ErrorCode::ScheduleInvalid),
        (
            set("0 7 * * *", Some("Nowhere")),
            ErrorCode::ScheduleInvalid,
        ),
        (set("* * * * *", None), ErrorCode::ScheduleTooFrequent),
    ] {
        let e = hub
            .deployer
            .set_schedule(space.id, hub.user, &bad, None)
            .await
            .unwrap_err();
        assert_eq!(e.code, code, "{bad:?}");
    }
    // A revision read before another change of the settings is a
    // conflict, and nothing is stored.
    let read = hub.reload(space.id).await.revision;
    let mut other = hub.reload(space.id).await.settings;
    other.job.retries = Some(3);
    hub.deployer
        .change_settings(space.id, hub.user, other, Some(read), false)
        .await
        .unwrap();
    let e = hub
        .deployer
        .set_schedule(space.id, hub.user, &set("*/7 * * * *", None), Some(read))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::ConflictRevision);
    let stored = hub.reload(space.id).await;
    assert_eq!(stored.settings.job.retries, Some(3));
    assert_eq!(stored.settings.job.schedule.as_deref(), Some("0 7 * * 1-5"));
    let read = stored.revision;
    hub.deployer
        .set_schedule(space.id, hub.user, &set("*/7 * * * *", None), Some(read))
        .await
        .unwrap();
    let e = hub
        .deployer
        .clear_schedule(space.id, hub.user, Some(read))
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::ConflictRevision);
    let read = hub.reload(space.id).await.revision;
    hub.deployer
        .clear_schedule(space.id, hub.user, Some(read))
        .await
        .unwrap();
    assert!(hub.store.schedule(space.id).await.unwrap().is_none());
    let service = hub.space("api").await;
    assert_eq!(
        hub.deployer
            .set_schedule(service.id, hub.user, &set("0 7 * * *", None), None)
            .await
            .unwrap_err()
            .code,
        ErrorCode::ScheduleNotJob
    );
}

/// The firings from `from` to `to`, looked at every thirty seconds.
async fn fired_over(hub: &Hub, space: SpaceId, from: &str, to: &str) -> Vec<i64> {
    set_wall(hub, ms(from));
    let end = ms(to);
    while hub.now() < end {
        hub.clock.advance(Duration::from_secs(30));
        tick(hub).await;
    }
    let mut at: Vec<i64> = runs(hub, space)
        .await
        .into_iter()
        .filter_map(|r| r.scheduled_for)
        .collect();
    at.sort_unstable();
    at
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clock_changes_fire_a_fixed_time_once_and_an_interval_in_real_time() {
    // Warsaw goes forward on 29 March 2026 at 02:00 (01:00Z) and back on
    // 25 October at 03:00 (01:00Z).
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-03-28T20:00:00Z"));
    let daily = script(
        &hub,
        "daily",
        "schedule = \"30 2 * * *\"\ntimezone = \"Europe/Warsaw\"\nmissed = \"run_once\"\n",
    )
    .await;
    // Forward: once, at 03:00+02:00, the first instant after the gap.
    let at = fired_over(
        &hub,
        daily.id,
        "2026-03-28T22:00:00Z",
        "2026-03-29T04:00:00Z",
    )
    .await;
    assert_eq!(at, [ms("2026-03-29T01:00:00Z")]);

    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-10-24T20:00:00Z"));
    let daily = script(
        &hub,
        "daily",
        "schedule = \"30 2 * * *\"\ntimezone = \"Europe/Warsaw\"\n",
    )
    .await;
    // Back: once, at the first 02:30.
    let at = fired_over(
        &hub,
        daily.id,
        "2026-10-24T22:00:00Z",
        "2026-10-25T04:00:00Z",
    )
    .await;
    assert_eq!(at, [ms("2026-10-25T00:30:00Z")]);

    // Every fifteen minutes: four in every real hour, on both days.
    for (day_from, day_to) in [
        ("2026-03-28T22:00:00Z", "2026-03-29T03:00:00Z"),
        ("2026-10-24T22:00:00Z", "2026-10-25T03:00:00Z"),
    ] {
        let hub = Hub::new().await;
        set_wall(&hub, ms(day_from));
        let space = script(
            &hub,
            "often",
            "schedule = \"*/15 * * * *\"\ntimezone = \"Europe/Warsaw\"\nconcurrency = \"allow\"\n",
        )
        .await;
        let at = fired_over(&hub, space.id, day_from, day_to).await;
        assert_eq!(at.len(), 20, "{day_from}");
        for pair in at.windows(2) {
            assert_eq!(pair[1] - pair[0], 15 * MINUTE, "{day_from}");
        }
    }
}

/// A space with no version whose schedule is set through the API.
async fn waiting(hub: &Hub, name: &str, fields: &str) -> Space {
    let space = hub
        .deployer
        .ensure_space(&name.parse().unwrap(), "script-bash", None, None, hub.user)
        .await
        .unwrap()
        .0;
    hub.deployer
        .set_schedule(
            space.id,
            hub.user,
            &SetSchedule {
                schedule: fields.into(),
                timezone: Some("Europe/Warsaw".into()),
                missed: None,
            },
            None,
        )
        .await
        .unwrap();
    space
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_look_with_nothing_due_reads_no_space() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T05:00:00Z"));
    let count = 40;
    for i in 0..count {
        waiting(&hub, &format!("report-{i}"), "0 7 * * *").await;
    }
    // The first look works out each schedule's next firing once.
    assert_eq!(tick(&hub).await.looked_at, count);
    for at in [
        "2026-12-01T05:00:05Z",
        "2026-12-01T05:30:00Z",
        "2026-12-01T05:59:59Z",
    ] {
        pass_to(&hub, ms(at));
        assert_eq!(
            tick(&hub).await,
            openseat_deploy::TickReport::default(),
            "{at}"
        );
    }
    // At the firing every schedule is read once, and then none again.
    pass_to(&hub, ms("2026-12-01T06:00:02Z"));
    let report = tick(&hub).await;
    assert_eq!(report.looked_at, count);
    assert_eq!(report.missed, u64::try_from(count).unwrap());
    pass_to(&hub, ms("2026-12-01T06:00:07Z"));
    assert_eq!(tick(&hub).await, openseat_deploy::TickReport::default());
    let row = hub
        .store
        .schedule(
            hub.store
                .space_by_name("report-0")
                .await
                .unwrap()
                .unwrap()
                .id,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.next_at, Some(ms("2026-12-02T06:00:00Z")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_schedule_that_does_not_parse_is_read_once_per_change() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T05:00:00Z"));
    let space = waiting(&hub, "old-report", "0 7 * * *").await;
    // As an earlier release might have stored it.
    let mut stored = hub.reload(space.id).await;
    stored.settings.job.schedule = Some("61 7 * * *".into());
    stored.updated_at = hub.now();
    hub.store.update_space(&stored).await.unwrap();
    let report = tick(&hub).await;
    assert_eq!(report.looked_at, 1);
    for _ in 0..5 {
        hub.clock.advance(Duration::from_secs(5));
        assert_eq!(tick(&hub).await, openseat_deploy::TickReport::default());
    }
    pass_to(&hub, ms("2026-12-01T06:00:05Z"));
    assert_eq!(tick(&hub).await.looked_at, 0);
    // A valid schedule set again is read and fires.
    let mut stored = hub.reload(space.id).await;
    stored.settings.job.schedule = Some("10 7 * * *".into());
    stored.updated_at = hub.now();
    hub.store.update_space(&stored).await.unwrap();
    assert_eq!(tick(&hub).await.looked_at, 1);
    pass_to(&hub, ms("2026-12-01T06:10:01Z"));
    let report = tick(&hub).await;
    assert_eq!((report.looked_at, report.missed), (1, 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_that_is_not_a_refusal_keeps_the_firing_for_the_next_look() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T05:59:00Z"));
    let space = script(&hub, "nightly", "schedule = \"0 6 * * *\"\n").await;
    tick(&hub).await;
    // Settings the run cannot be started with, as a fault of the Hub
    // would leave them: not one of the refusals of `concurrency`.
    let good = hub.reload(space.id).await;
    let mut broken = good.clone();
    broken.settings.job.retries = Some(99);
    let broken = hub.store.update_space(&broken).await.unwrap();
    pass_to(&hub, ms("2026-12-01T06:00:02Z"));
    assert!(
        hub.deployer
            .tick_schedules()
            .await
            .unwrap()
            .started
            .is_empty()
    );
    let row = hub.store.schedule(space.id).await.unwrap().unwrap();
    assert!(row.mark < ms("2026-12-01T06:00:00Z"), "the mark moved");
    assert!(
        hub.events
            .all()
            .iter()
            .all(|e| e.kind != "schedule.firing_refused" && e.kind != "schedule.firings_missed")
    );
    // The next look, while the firing is on time, starts it.
    let mut fixed = broken;
    fixed.settings = good.settings;
    hub.store.update_space(&fixed).await.unwrap();
    pass_to(&hub, ms("2026-12-01T06:00:07Z"));
    let report = tick(&hub).await;
    assert_eq!(report.started.len(), 1);
    let run = hub.deployer.run(report.started[0]).await.unwrap();
    assert_eq!(run.scheduled_for, Some(ms("2026-12-01T06:00:00Z")));
    hub.deployer.release_runs();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_that_stays_is_given_up_once_the_firing_is_late_even_with_run_once() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T05:59:00Z"));
    let space = script(
        &hub,
        "nightly",
        "schedule = \"0 6 * * *\"\nmissed = \"run_once\"\n",
    )
    .await;
    tick(&hub).await;
    let mut broken = hub.reload(space.id).await;
    broken.settings.job.retries = Some(99);
    hub.store.update_space(&broken).await.unwrap();
    // On time: kept for the next look.
    pass_to(&hub, ms("2026-12-01T06:00:02Z"));
    assert!(hub.deployer.tick_schedules().await.is_ok());
    let row = hub.store.schedule(space.id).await.unwrap().unwrap();
    assert!(row.mark < ms("2026-12-01T06:00:00Z"), "the mark moved");
    // Late: dealt with as refused, with the error's code, and not tried
    // again.
    pass_to(&hub, ms("2026-12-01T06:01:05Z"));
    let report = tick(&hub).await;
    assert_eq!((report.started.len(), report.refused), (0, 1));
    let row = hub.store.schedule(space.id).await.unwrap().unwrap();
    assert_eq!(row.mark, ms("2026-12-01T06:00:00Z"));
    let refused: Vec<_> = hub
        .events
        .all()
        .into_iter()
        .filter(|e| e.kind == "schedule.firing_refused")
        .collect();
    assert_eq!(refused.len(), 1);
    pass_to(&hub, ms("2026-12-01T06:01:10Z"));
    let report = tick(&hub).await;
    assert_eq!((report.looked_at, report.refused), (0, 0));
    assert!(runs(&hub, space.id).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resuming_without_a_look_during_the_pause_starts_no_firing_of_it() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T06:50:00Z"));
    let space = script(
        &hub,
        "hourly",
        "schedule = \"0 * * * *\"\nmissed = \"run_once\"\n",
    )
    .await;
    tick(&hub).await;
    hub.deployer
        .pause_schedule(space.id, hub.user, true)
        .await
        .unwrap();
    // No look while paused: 07:00 and 08:00 pass.
    pass_to(&hub, ms("2026-12-01T08:00:30Z"));
    hub.deployer
        .pause_schedule(space.id, hub.user, false)
        .await
        .unwrap();
    let report = tick(&hub).await;
    assert!(report.started.is_empty(), "{report:?}");
    assert_eq!(report.missed, 0);
    assert!(missed_events(&hub).is_empty());
    assert!(runs(&hub, space.id).await.is_empty());
    // The next firing after the resume starts.
    pass_to(&hub, ms("2026-12-01T09:00:02Z"));
    let report = tick(&hub).await;
    assert_eq!(report.started.len(), 1);
    let run = hub.deployer.run(report.started[0]).await.unwrap();
    assert_eq!(run.scheduled_for, Some(ms("2026-12-01T09:00:00Z")));
    hub.deployer.release_runs();
}

// Variants of a document (stage 3d, piece 3d.2-B): each schedule of a
// variant fires runs of that variant by the same rules, and the space's
// schedules share one daily budget.

const PARAMS: &str = "[params.region]\ntype = \"string\"\ndefault = \"EMEA\"\n";

fn report_project(more: &str) -> String {
    format!(
        "schema_version = 1\n\n[space]\nname = \"report\"\ntype = \"quarto\"\n\n{PARAMS}\n{more}"
    )
}

/// `[variants.<name>]` with a region, and a schedule when one is given.
fn variant(name: &str, schedule: Option<&str>) -> String {
    let schedule = schedule.map_or(String::new(), |s| format!("schedule = \"{s}\"\n"));
    format!("[variants.{name}]\nparams = {{ region = \"APAC\" }}\n{schedule}\n")
}

async fn deploy_report(hub: &Hub, space: SpaceId, project: &str) {
    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "default")]));
    hub.deploy(
        space,
        &[("openseat.toml", project), ("report.qmd", "# Report\n")],
    )
    .await;
    // The deployment queued a refresh of each variant: they end before
    // the test goes on, so that no firing meets one.
    for _ in 0..4000 {
        let refreshing = hub
            .store
            .list_unfinished_runs()
            .await
            .unwrap()
            .into_iter()
            .any(|run| run.space_id == space && run.trigger == RunTrigger::Refresh);
        if !refreshing {
            return;
        }
        hub.breathe().await;
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("the refresh runs did not end");
}

async fn report(hub: &Hub, project: &str) -> Space {
    hub.deployer.start_runner();
    let space = hub
        .deployer
        .ensure_space(&"report".parse().unwrap(), "quarto", None, None, hub.user)
        .await
        .unwrap()
        .0;
    deploy_report(hub, space.id, project).await;
    hub.reload(space.id).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_variants_schedule_fires_runs_of_that_variant() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T06:50:00Z"));
    let project = report_project(&format!(
        "{}{}",
        variant("apac", Some("0 7 * * *")),
        variant("emea", None)
    ));
    let space = report(&hub, &project).await;
    // Shown by itself; the default has none, `emea` none, `x` is unknown.
    let shown = hub
        .deployer
        .variant_schedule_of(space.id, "apac")
        .await
        .unwrap();
    assert_eq!(shown.schedule, "0 7 * * *");
    assert_eq!(shown.state, ScheduleState::Active);
    assert_eq!(shown.next[0], "2026-12-01T07:00:00+00:00");
    let all = hub.deployer.variant_schedules(space.id).await.unwrap();
    assert_eq!(all.keys().collect::<Vec<_>>(), ["apac"]);
    assert_eq!(all["apac"], shown);
    for (name, code) in [
        ("", ErrorCode::ScheduleNotSet),
        ("emea", ErrorCode::ScheduleNotSet),
        ("x", ErrorCode::VariantsUnknown),
    ] {
        let e = hub
            .deployer
            .variant_schedule_of(space.id, name)
            .await
            .unwrap_err();
        assert_eq!(e.code, code, "{name}");
    }
    assert!(hub.store.schedule(space.id).await.unwrap().is_none());

    hub.fake
        .push_run_behaviour(RunBehaviour::succeeds(&[("index.html", "apac")]));
    pass_to(&hub, ms("2026-12-01T07:00:02Z"));
    let report = tick(&hub).await;
    assert_eq!(report.started.len(), 1);
    let run = hub.deployer.run(report.started[0]).await.unwrap();
    assert_eq!(run.variant, "apac");
    assert_eq!(run.trigger, RunTrigger::Schedule);
    assert_eq!(run.scheduled_for, Some(ms("2026-12-01T07:00:00Z")));
    assert_eq!(run.requested_by, None);
    assert_eq!(
        serde_json::Value::Object(run.params.clone().unwrap()),
        serde_json::json!({ "region": "APAC" })
    );
    assert_eq!(
        hub.events.last("run.queued").unwrap().detail["variant"],
        "apac"
    );
    assert_eq!(ended(&hub, run.id).await.state, RunState::Succeeded);
    let row = hub
        .store
        .variant_schedule(space.id, "apac")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.last_run_id, Some(run.id));
    let last = hub
        .deployer
        .variant_schedule_of(space.id, "apac")
        .await
        .unwrap()
        .last
        .unwrap();
    assert_eq!(last.run_id, run.id);
    assert!(tick(&hub).await.started.is_empty());

    // Paused by itself, with its name in the events.
    let paused = hub
        .deployer
        .pause_variant_schedule(space.id, "apac", hub.user, true)
        .await
        .unwrap();
    assert_eq!(paused.state, ScheduleState::Paused);
    assert_eq!(
        hub.events.last("schedule.paused").unwrap().detail["variant"],
        "apac"
    );
    assert_eq!(
        hub.deployer
            .pause_variant_schedule(space.id, "emea", hub.user, true)
            .await
            .unwrap_err()
            .code,
        ErrorCode::ScheduleNotSet
    );
    pass_to(&hub, ms("2026-12-02T07:00:02Z"));
    assert!(tick(&hub).await.started.is_empty());
    hub.deployer
        .pause_variant_schedule(space.id, "apac", hub.user, false)
        .await
        .unwrap();
    assert_eq!(
        hub.events.last("schedule.resumed").unwrap().detail["variant"],
        "apac"
    );

    // Missed firings: the same rule, the event names the variant. The
    // resume moved the mark; 07:00 on the 3rd and the 4th are late.
    pass_to(&hub, ms("2026-12-04T09:00:00Z"));
    let report = tick(&hub).await;
    assert!(report.started.is_empty());
    assert_eq!(report.missed, 2);
    let missed = hub.events.last("schedule.firings_missed").unwrap();
    assert_eq!(missed.detail["variant"], "apac");
    assert_eq!(missed.detail["reason"], "late");

    // A deployment that changes the variant's schedule says so, with its
    // name; one that removes the variant removes its row.
    let changed = report_project(&format!(
        "{}{}",
        variant("apac", Some("0 8 * * *")),
        variant("emea", None)
    ));
    deploy_report(&hub, space.id, &changed).await;
    let event = hub.events.last("schedule.changed").unwrap();
    assert_eq!(event.detail["variant"], "apac");
    assert_eq!(event.detail["by"], "deployment");
    assert_eq!(event.detail["old"]["schedule"], "0 7 * * *");
    assert_eq!(event.detail["new"]["schedule"], "0 8 * * *");
    deploy_report(&hub, space.id, &report_project(&variant("emea", None))).await;
    assert!(
        hub.store
            .variant_schedule(space.id, "apac")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        hub.events.last("schedule.changed").unwrap().detail["new"],
        serde_json::Value::Null
    );
    assert_eq!(
        hub.deployer
            .variant_schedule_of(space.id, "apac")
            .await
            .unwrap_err()
            .code,
        ErrorCode::VariantsUnknown
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn firings_of_variants_in_one_minute_refuse_none_of_another() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T06:50:00Z"));
    let project = report_project(&format!(
        "[job]\nconcurrency = \"skip\"\nschedule = \"0 7 * * *\"\n\n{}{}{}",
        variant("a", Some("0 7 * * *")),
        variant("b", Some("0-1 7 * * *")),
        variant("c", Some("0 7 * * *")),
    ));
    let space = report(&hub, &project).await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    pass_to(&hub, ms("2026-12-01T07:00:01Z"));
    // The default and three variants fire in the same minute: four runs.
    let report = tick(&hub).await;
    assert_eq!(report.started.len(), 4, "{report:?}");
    assert_eq!(report.refused, 0);
    let mut variants: Vec<String> = runs(&hub, space.id)
        .await
        .into_iter()
        .filter(|r| r.trigger == RunTrigger::Schedule)
        .map(|r| r.variant)
        .collect();
    variants.sort();
    assert_eq!(variants, ["", "a", "b", "c"]);
    // `limits.runs_per_space` is 2: two go, and no more.
    let mut two = false;
    for _ in 0..4000 {
        hub.clock.advance(Duration::from_millis(500));
        hub.breathe().await;
        let going = hub.fake.running_runs().len();
        assert!(going <= 2, "{going} go at once");
        if going == 2 {
            two = true;
            break;
        }
    }
    assert!(two, "two runs never went at once");
    for _ in 0..10 {
        hub.clock.advance(Duration::from_millis(500));
        hub.breathe().await;
        assert_eq!(hub.fake.running_runs().len(), 2);
    }
    // A second firing of `b` while its run waits or goes is refused.
    pass_to(&hub, ms("2026-12-01T07:01:01Z"));
    let report = tick(&hub).await;
    assert_eq!((report.started.len(), report.refused), (0, 1));
    let refused = hub.events.last("schedule.firing_refused").unwrap();
    assert_eq!(refused.reason, Some(ErrorCode::RunAlreadyActive));
    assert_eq!(refused.detail["variant"], "b");
    let fired = runs(&hub, space.id).await;
    let fired = fired.iter().filter(|r| r.trigger == RunTrigger::Schedule);
    assert_eq!(fired.count(), 4);
    hub.deployer.release_runs();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_firing_of_a_variant_that_finds_the_queue_full_is_refused() {
    let hub = Hub::with(DeployConfig {
        runs: RunLimits {
            queue: 3,
            per_space: 1,
            ..RunLimits::default()
        },
        ..config()
    })
    .await;
    set_wall(&hub, ms("2026-12-01T06:50:00Z"));
    let project = report_project(&format!(
        "[job]\nconcurrency = \"allow\"\n\n{}",
        variant("apac", Some("0 7 * * *"))
    ));
    let space = report(&hub, &project).await;
    hub.fake.set_run_behaviour(RunBehaviour::Hangs);
    // One run goes and three wait: the queue is full.
    let mut ids = Vec::new();
    for _ in 0..4 {
        let run = hub
            .deployer
            .request_run(space.id, Some(hub.user))
            .await
            .unwrap();
        ids.push(run.id);
        if ids.len() == 1 {
            hub.until("the first run to run", || async {
                hub.fake.running_runs().contains(&run.id)
            })
            .await;
        }
    }
    pass_to(&hub, ms("2026-12-01T07:00:01Z"));
    let report = tick(&hub).await;
    assert_eq!((report.started.len(), report.refused), (0, 1));
    let refused = hub.events.last("schedule.firing_refused").unwrap();
    assert_eq!(refused.reason, Some(ErrorCode::RunQueueFull));
    assert_eq!(refused.detail["variant"], "apac");
    // The mark moved: the firing is not tried again.
    assert_eq!(tick(&hub).await.refused, 0);
    let row = hub
        .store
        .variant_schedule(space.id, "apac")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.mark, ms("2026-12-01T07:00:00Z"));
    assert_eq!(row.last_run_id, None);
    hub.deployer.release_runs();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spaces_schedules_together_share_the_daily_budget() {
    let hub = Hub::new().await;
    set_wall(&hub, ms("2026-12-01T06:50:00Z"));
    // 144 firings a day each: alone, and two together, within 288.
    let two = format!(
        "{}{}",
        variant("a", Some("*/10 * * * *")),
        variant("b", Some("5-59/10 * * * *"))
    );
    let space = report(&hub, &report_project(&two)).await;
    // With the default's 24 more they go beyond it.
    let project = report_project(&format!("[job]\nschedule = \"0 * * * *\"\n\n{two}"));
    let begun = hub
        .begin(
            space.id,
            &[("openseat.toml", &project), ("report.qmd", "# Report\n")],
        )
        .await;
    let ended = hub.finish(begun.id).await;
    let e = hub
        .assert_failed(&ended, ErrorCode::ScheduleTooFrequent, Phase::Plan)
        .await;
    assert!(e.message.contains("312 times a day"), "{}", e.message);
    // So is a schedule of the default set through the API.
    let e = hub
        .deployer
        .set_schedule(
            space.id,
            hub.user,
            &SetSchedule {
                schedule: "0 7 * * *".into(),
                timezone: None,
                missed: None,
            },
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::ScheduleTooFrequent);
    assert!(hub.reload(space.id).await.settings.job.schedule.is_none());
}
