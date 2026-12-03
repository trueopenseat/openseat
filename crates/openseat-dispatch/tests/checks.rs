//! The plan's health check and its warm-up request, with the fake backend
//! and a clock the tests move by hand. Both are unstable parts of the
//! content-type interface (stage 2a, A12). Core specification, section 4:
//! a starting instance is ready when its readiness check passes "and the
//! warm-up request, if any"; a ready instance has crashed when "the
//! health check fails `health_failures` times in a row".

mod common;

use common::{App, Hub, secs};
use openseat_dispatch::{Gate, InstanceState, Request, SpaceState};
use openseat_exec::fake::{Behaviour, Call};
use openseat_types::error::ErrorCode;
use openseat_types::id::InstanceId;
use openseat_types::units;
use std::time::Duration;

/// The paths the backend was asked to probe, in order.
fn probed(h: &Hub) -> Vec<String> {
    h.fake
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Probe { path, .. } => Some(path),
            _ => None,
        })
        .collect()
}

async fn deployed(h: &Hub, app: &App, hash: &str) -> InstanceId {
    let change = h.d.set_spec(app.space, app.spec(hash), Gate::Deploy);
    h.settle().await;
    change.wait().await.expect("the deployment succeeds");
    let ready = h.in_state(app.space, InstanceState::Ready);
    assert_eq!(ready.len(), 1);
    ready[0].clone()
}

#[tokio::test]
async fn an_instance_is_ready_only_after_its_one_warm_up_request_was_answered() {
    let h = Hub::new();
    let app = App::request().with_warmup("/warm");
    h.fake.push_behaviour(Behaviour::ReadyAfterProbes(1));
    let change = h.d.set_spec(app.space, app.spec("h1"), Gate::Deploy);
    h.settle().await;
    // The readiness check has failed once; nothing was warmed up.
    assert_eq!(probed(&h), ["/"]);
    assert_eq!(h.in_state(app.space, InstanceState::Starting).len(), 1);
    h.advance(secs(1)).await;
    // Readiness passed, and the warm-up request followed at once, one
    // time, before the instance was marked ready.
    assert_eq!(probed(&h), ["/", "/", "/warm"]);
    assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 1);
    change.wait().await.unwrap();
    assert_eq!(h.d.status(app.space).unwrap().state, SpaceState::Serving);
    // It is not sent again.
    h.run(secs(30)).await;
    assert_eq!(probed(&h).iter().filter(|p| *p == "/warm").count(), 1);
    assert_eq!(h.events.count("instance.ready"), 1);
}

#[tokio::test]
async fn an_instance_whose_warm_up_request_fails_does_not_become_ready() {
    let h = Hub::new();
    let app = App::request().with_warmup("/warm");
    h.fake.fail_probes_of("/warm", true);
    let change = h.d.set_spec(app.space, app.spec("h1"), Gate::Deploy);
    h.settle().await;
    // One request, not repeated: the instance has crashed and serves
    // nothing, and the deployment fails with the reason.
    assert_eq!(probed(&h), ["/", "/warm"]);
    assert!(h.in_state(app.space, InstanceState::Ready).is_empty());
    assert_eq!(h.events.count("instance.ready"), 0);
    assert_eq!(h.events.count("instance.warmup_failed"), 1);
    assert_eq!(
        h.events.last_cause("instance.crashed").as_deref(),
        Some("warmup_failed")
    );
    let failure = change.wait().await.unwrap_err();
    assert_eq!(failure.reason, Some(ErrorCode::InstanceReadinessTimeout));
}

#[tokio::test]
async fn a_plan_without_a_warm_up_or_a_health_check_probes_the_readiness_path_only() {
    let h = Hub::new();
    let app = App::request().tune(|s| s.capacity.min_instances = Some(1));
    deployed(&h, &app, "h1").await;
    h.run(secs(60)).await;
    assert_eq!(probed(&h), ["/"]);
}

#[tokio::test]
async fn a_ready_instance_is_asked_its_health_check_at_the_interval_of_the_plan() {
    let h = Hub::new();
    let app = App::request()
        .with_health("/healthz", secs(10))
        .tune(|s| s.capacity.min_instances = Some(1));
    let first = deployed(&h, &app, "h1").await;
    let health = |h: &Hub| probed(h).iter().filter(|p| *p == "/healthz").count();
    let before = health(&h);
    h.run(secs(60)).await;
    let made = health(&h) - before;
    assert!((5..=7).contains(&made), "{made} checks in a minute");
    assert_eq!(h.state_of(app.space, &first), Some(InstanceState::Ready));
    assert_eq!(h.events.count("instance.crashed"), 0);
}

#[tokio::test]
async fn an_instance_that_fails_its_health_check_often_enough_has_crashed_and_is_replaced() {
    let h = Hub::new();
    let app = App::request().with_health("/healthz", secs(5)).tune(|s| {
        s.capacity.min_instances = Some(1);
        s.capacity.health_failures = Some(3);
    });
    let first = deployed(&h, &app, "h1").await;

    // Two failures and a success: the count starts again.
    h.fake.fail_probes_of("/healthz", true);
    h.run(secs(10)).await;
    assert_eq!(h.events.count("instance.health_check_failed"), 2);
    h.fake.fail_probes_of("/healthz", false);
    h.run(secs(5)).await;
    assert_eq!(h.state_of(app.space, &first), Some(InstanceState::Ready));

    // Three in a row: crashed, while its process still runs.
    h.fake.fail_probes_of("/healthz", true);
    h.run(secs(10)).await;
    assert_eq!(h.state_of(app.space, &first), Some(InstanceState::Ready));
    h.run(secs(5)).await;
    assert_eq!(h.state_of(app.space, &first), Some(InstanceState::Crashed));
    assert_eq!(
        h.events.last_cause("instance.crashed").as_deref(),
        Some("unhealthy")
    );
    // The crashed instance is stopped and not restarted in place: another
    // one takes its place once the check passes again.
    h.fake.fail_probes_of("/healthz", false);
    h.run(secs(5)).await;
    let ready = h.in_state(app.space, InstanceState::Ready);
    assert_eq!(ready.len(), 1);
    assert_ne!(ready[0], first);
    assert!(h.stops().iter().any(|(id, _)| id == &first));
}

#[tokio::test]
async fn an_unhealthy_instance_that_is_answering_a_request_is_asked_to_end_before_it_is_killed() {
    let h = Hub::new();
    let app = App::request().with_health("/healthz", secs(5)).tune(|s| {
        s.capacity.min_instances = Some(1);
        s.capacity.health_failures = Some(1);
        s.capacity.stop_grace = Some(units::Duration::from_secs(7));
    });
    // The health check fails until one more instance has crashed.
    async fn one_turns_unhealthy(h: &Hub) {
        let before = h.events.count("instance.crashed");
        h.fake.fail_probes_of("/healthz", true);
        for _ in 0..10 {
            if h.events.count("instance.crashed") > before {
                break;
            }
            h.run(secs(1)).await;
        }
        h.fake.fail_probes_of("/healthz", false);
        assert_eq!(h.events.count("instance.crashed"), before + 1);
        assert_eq!(
            h.events.last_cause("instance.crashed").as_deref(),
            Some("unhealthy")
        );
        h.settle().await;
    }
    let stop_of = |id: &InstanceId| {
        h.stops()
            .into_iter()
            .find(|(stopped, _)| stopped == id)
            .map(|(_, grace)| grace)
    };

    // With a request in hand: the stop gives it the stop grace, so that
    // the visitor's answer is not cut off half-way.
    let busy = deployed(&h, &app, "h1").await;
    let lease = h.lease(app.space, Request::page()).await;
    assert_eq!(lease.instance_id(), &busy);
    one_turns_unhealthy(&h).await;
    assert_eq!(h.state_of(app.space, &busy), Some(InstanceState::Crashed));
    assert_eq!(stop_of(&busy), Some(secs(7)));
    drop(lease);
    // Another takes its place, as after any crash.
    h.run(secs(10)).await;
    let ready = h.in_state(app.space, InstanceState::Ready);
    assert_eq!(ready.len(), 1);
    let idle = ready[0].clone();
    assert_ne!(idle, busy);

    // With nothing in hand there is nothing to wait for.
    one_turns_unhealthy(&h).await;
    assert_eq!(stop_of(&idle), Some(Duration::ZERO));
}

#[tokio::test]
async fn one_failed_health_check_is_enough_where_the_space_allows_one() {
    let h = Hub::new();
    let app = App::request().with_health("/healthz", secs(5)).tune(|s| {
        s.capacity.min_instances = Some(1);
        s.capacity.health_failures = Some(1);
    });
    let first = deployed(&h, &app, "h1").await;
    h.fake.fail_probes_of("/healthz", true);
    h.run(secs(5)).await;
    assert_eq!(h.state_of(app.space, &first), Some(InstanceState::Crashed));
}

#[tokio::test]
async fn a_draining_instance_is_not_asked_the_health_check() {
    let h = Hub::new();
    let app = App::request()
        .with_health("/healthz", secs(1))
        .tune(|s| s.capacity.min_instances = Some(1));
    let first = deployed(&h, &app, "h1").await;
    // A lease keeps the old instance draining when the spec changes.
    let lease = h.lease(app.space, openseat_dispatch::Request::page()).await;
    let change = h.d.set_spec(app.space, app.spec("h2"), Gate::Deploy);
    h.settle().await;
    change.wait().await.unwrap();
    assert_eq!(h.state_of(app.space, &first), Some(InstanceState::Draining));
    h.fake.clear_calls();
    h.fake.fail_probes_of("/healthz", true);
    h.run(secs(2)).await;
    // The draining one is left alone; the failures are the new one's.
    assert_eq!(h.state_of(app.space, &first), Some(InstanceState::Draining));
    let asked_of_first = h
        .fake
        .calls()
        .into_iter()
        .any(|call| matches!(call, Call::Probe { instance, .. } if instance == first));
    assert!(!asked_of_first);
    drop(lease);
}

/// Yields until `done` says so; for the moments in which a call to the
/// backend is under way and the dispatcher cannot settle.
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..100_000 {
        if done() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("never: {what}");
}

fn stops(h: &Hub) -> usize {
    h.fake
        .calls()
        .into_iter()
        .filter(|call| matches!(call, Call::Stop { .. }))
        .count()
}

/// A warm-up request may take minutes. An instance that is to be stopped
/// meanwhile is stopped at once: the stop does not wait for the answer.
#[tokio::test]
async fn a_space_removed_while_a_warm_up_request_is_unanswered_has_its_instance_stopped_at_once() {
    let h = Hub::new();
    let mut app = App::request().with_warmup("/warm");
    app.warmup.as_mut().unwrap().timeout =
        Some(openseat_types::units::Duration::from_millis(600_000));
    h.fake.hold_probes_of("/warm", true);
    let _change = h.d.set_spec(app.space, app.spec("h1"), Gate::Deploy);
    until("the warm-up request is sent", || {
        probed(&h).contains(&"/warm".to_owned())
    })
    .await;
    assert_eq!(h.in_state(app.space, InstanceState::Starting).len(), 1);
    assert_eq!(stops(&h), 0);
    // No time passes: the clock is not moved.
    h.d.remove_space(app.space).await;
    h.settle().await;
    assert_eq!(stops(&h), 1);
    assert!(h.live(app.space).is_empty());
    assert_eq!(h.fake.instance_count(), 0);
    // The request that was given up is not answered into anything.
    h.fake.hold_probes_of("/warm", false);
    h.run(secs(5)).await;
    assert_eq!(stops(&h), 1);
}

/// The same for a health check that is under way when the instance's
/// user is dropped or the instance otherwise stops: here, a new spec with
/// no lease on the old instance.
#[tokio::test]
async fn an_instance_that_is_replaced_while_its_health_check_is_unanswered_is_stopped_at_once() {
    let h = Hub::new();
    let app = App::request().with_health("/healthz", secs(1));
    let first = deployed(&h, &app, "h1").await;
    h.fake.hold_probes_of("/healthz", true);
    h.clock.advance(secs(1));
    h.d.poke_all();
    until("the health check is sent", || {
        probed(&h).contains(&"/healthz".to_owned())
    })
    .await;
    assert_eq!(stops(&h), 0);
    h.d.remove_space(app.space).await;
    h.settle().await;
    assert_eq!(stops(&h), 1);
    assert_eq!(h.state_of(app.space, &first), None);
}

/// A request of a starting instance never has longer than what is left
/// of `startup_timeout`.
#[tokio::test]
async fn a_warm_up_request_has_no_longer_than_what_is_left_of_the_startup_timeout() {
    let h = Hub::new();
    let mut app = App::request().with_warmup("/warm").tune(|s| {
        s.capacity.startup_timeout = Some(openseat_types::units::Duration::from_millis(20_000))
    });
    app.warmup.as_mut().unwrap().timeout =
        Some(openseat_types::units::Duration::from_millis(600_000));
    h.fake.push_behaviour(Behaviour::ReadyAfterProbes(3));
    let _change = h.d.set_spec(app.space, app.spec("h1"), Gate::Deploy);
    h.settle().await;
    h.run(secs(5)).await;
    let timeouts: Vec<(String, std::time::Duration)> = h
        .fake
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Probe { path, timeout, .. } => Some((path, timeout)),
            _ => None,
        })
        .collect();
    let (_, warmup) = timeouts
        .iter()
        .find(|(path, _)| path == "/warm")
        .expect("the warm-up request was sent");
    // Three seconds of readiness checks had passed.
    assert!(
        *warmup <= secs(17) && *warmup >= secs(10),
        "the warm-up had {warmup:?}"
    );
    // No readiness check had longer than the whole.
    assert!(timeouts.iter().all(|(_, t)| *t <= secs(20)), "{timeouts:?}");
}
