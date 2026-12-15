//! Scenarios for the dispatcher, with the fake backend and a clock the
//! tests move by hand: one per row of the life-cycle tables of the core
//! specification, section 4, one per user journey that concerns
//! dispatch, and the cases named in the plan of stage 1.

mod common;

use common::{App, Hub, mins, secs};
use openseat_dispatch::{Acquired, DispatchOptions, Gate, InstanceState, Request, SpaceState};
use openseat_exec::InstanceRef;
use openseat_exec::fake::Behaviour;
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::{ContentSessionId, InstanceId, SpaceId, UserId, VersionId};
use openseat_types::settings::Assignment;
use openseat_types::spec::InstanceMetadata;
use openseat_types::units;
use std::collections::HashSet;
use std::time::Duration;

/// A signed-in browser: its page requests carry its user and content
/// session.
#[derive(Clone, Copy)]
struct Browser {
    user: UserId,
    content: ContentSessionId,
}

impl Browser {
    fn new() -> Self {
        Self {
            user: UserId::new(),
            content: ContentSessionId::new(),
        }
    }

    fn page(&self) -> Request {
        Request::page()
            .user(self.user)
            .content_session(self.content)
    }

    fn with_cookie(&self, routing: &str) -> Request {
        self.page().routing(routing)
    }
}

/// Deploys an application and waits until its first instance is ready.
async fn deployed(h: &Hub, app: &App, hash: &str) -> InstanceId {
    let change = h.d.set_spec(app.space, app.spec(hash), Gate::Deploy);
    h.settle().await;
    change.wait().await.expect("the deployment succeeds");
    let ready = h.in_state(app.space, InstanceState::Ready);
    assert_eq!(ready.len(), 1, "one instance is ready after a deployment");
    ready[0].clone()
}

/// Begins a session and confirms it with a second request, as a browser
/// does. Returns the instance and the routing value.
async fn open_session(h: &Hub, app: &App, browser: &Browser) -> (InstanceId, String) {
    let first = h.lease(app.space, browser.page()).await;
    let routing = first.routing_value().expect("a new session").to_owned();
    let instance = first.instance_id().clone();
    drop(first);
    let second = h.lease(app.space, browser.with_cookie(&routing)).await;
    assert_eq!(second.instance_id(), &instance);
    assert_eq!(second.routing_value(), None, "the cookie is set only once");
    drop(second);
    (instance, routing)
}

// ---------------------------------------------------------------------
// The instance life cycle, row by row.

#[tokio::test]
async fn a_starting_instance_becomes_ready_when_its_readiness_check_passes() {
    let h = Hub::new();
    let app = App::request();
    h.fake.push_behaviour(Behaviour::ReadyAfterProbes(2));
    let change = h.d.set_spec(app.space, app.spec("h1"), Gate::Deploy);
    h.settle().await;
    assert_eq!(h.in_state(app.space, InstanceState::Starting).len(), 1);
    assert_eq!(h.d.status(app.space).unwrap().state, SpaceState::Starting);
    // The check is repeated at the interval the plan gives: one second.
    h.advance(secs(1)).await;
    assert_eq!(h.in_state(app.space, InstanceState::Starting).len(), 1);
    h.advance(secs(1)).await;
    assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 1);
    change.wait().await.unwrap();
    assert_eq!(h.d.status(app.space).unwrap().state, SpaceState::Serving);
    assert_eq!(h.events.count("instance.starting"), 1);
    assert_eq!(h.events.count("instance.ready"), 1);
    // The backend was given the metadata a later Hub needs for adoption.
    let specs = h.fake.specs();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].metadata.space_id, app.space);
    assert_eq!(specs[0].metadata.version_id, app.version);
    assert_eq!(specs[0].metadata.spec_hash, "h1");
    assert_eq!(specs[0].metadata.instance_id, specs[0].instance_id);
    assert_eq!(specs[0].metadata.started_at, 1_780_000_000_000);
}

#[tokio::test]
async fn a_starting_instance_that_misses_the_startup_timeout_has_crashed() {
    let h = Hub::new();
    let app = App::request().tune(|s| {
        s.capacity.startup_timeout = Some(units::Duration::from_secs(20));
    });
    h.fake.set_behaviour(Behaviour::NeverReady);
    let change = h.d.set_spec(app.space, app.spec("h1"), Gate::Deploy);
    h.settle().await;
    // A timeout fires within one second of its value: not at 19 s, and at
    // 20 s it has.
    h.run(secs(19)).await;
    assert_eq!(h.in_state(app.space, InstanceState::Starting).len(), 1);
    assert_eq!(h.events.count("instance.crashed"), 0);
    h.run(secs(1)).await;
    assert_eq!(h.events.count("instance.crashed"), 1);
    assert_eq!(
        h.events.last_reason("instance.crashed"),
        Some(ErrorCode::InstanceReadinessTimeout)
    );
    let failure = change.wait().await.unwrap_err();
    assert_eq!(failure.code, ErrorCode::SettingsNewSpecNotReady);
    assert_eq!(failure.reason, Some(ErrorCode::InstanceReadinessTimeout));
    // The workload was stopped and nothing is left of it.
    assert_eq!(h.stops().len(), 1);
    assert_eq!(h.fake.instance_count(), 0);
    assert_eq!(h.in_state(app.space, InstanceState::Crashed).len(), 1);
    assert_eq!(h.d.host_instances(), 0);
}

#[tokio::test]
async fn a_starting_instance_whose_process_exits_has_crashed() {
    let h = Hub::new();
    let app = App::request();
    h.fake.push_behaviour(Behaviour::ExitsAtStart { code: 3 });
    let change = h.d.set_spec(app.space, app.spec("h1"), Gate::Deploy);
    h.settle().await;
    assert_eq!(
        h.events.last_reason("instance.crashed"),
        Some(ErrorCode::InstanceExitedAtStart)
    );
    let failure = change.wait().await.unwrap_err();
    assert_eq!(failure.reason, Some(ErrorCode::InstanceExitedAtStart));
    assert!(h.live(app.space).is_empty());
}

#[tokio::test]
async fn a_start_the_backend_refuses_counts_as_a_crash_at_start() {
    let h = Hub::new();
    let app = App::request();
    h.fake.push_behaviour(Behaviour::StartFails(Error::new(
        ErrorCode::IsolationProtectionMissing,
        "no sandbox",
    )));
    let change = h.d.set_spec(app.space, app.spec("h1"), Gate::Deploy);
    h.settle().await;
    let failure = change.wait().await.unwrap_err();
    assert_eq!(failure.code, ErrorCode::SettingsNewSpecNotReady);
    // The backend's own reason is in the event log.
    let failed = h.events.of("instance.start_failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(
        failed[0].reason,
        Some(ErrorCode::IsolationProtectionMissing)
    );
    assert!(h.live(app.space).is_empty());
}

/// C147(1): a start the backend's kind refused before it made anything
/// (a keep tag that could not be added, a space's data in the middle of a
/// move) is no crash at start: it feeds no crash-loop count, and the
/// deployment's candidate fails with the refusal's own code, not as the
/// content's fault. Mutation caught: the kind's mark not read as a refusal
/// before the start (the start then counts as `instance.exited_at_start`).
#[tokio::test]
async fn a_start_a_kind_refused_before_it_made_anything_is_no_crash() {
    let h = Hub::new();
    let app = App::request();
    for _ in 0..5 {
        h.fake.push_behaviour(Behaviour::StartFails(
            openseat_exec::error::mark_not_started(Error::new(
                ErrorCode::BackendRuntimeUnavailable,
                "the keep tag of the image cannot be added now; nothing was started",
            )),
        ));
    }
    let change = h.d.set_spec(app.space, app.spec("h1"), Gate::Deploy);
    h.settle().await;
    let failure = change.wait().await.unwrap_err();
    assert_eq!(
        failure.code,
        ErrorCode::BackendRuntimeUnavailable,
        "{failure:?}"
    );
    assert_ne!(failure.reason, Some(ErrorCode::InstanceExitedAtStart));
    assert!(h.events.of("instance.crashed").is_empty());
    assert!(h.events.of("space.crash_loop").is_empty());
    let failed = h.events.of("instance.start_failed");
    assert!(!failed.is_empty());
    assert_eq!(failed[0].reason, Some(ErrorCode::BackendRuntimeUnavailable));
    assert!(h.live(app.space).is_empty());
}

/// Stage 6, §6 "Reasons a pod does not start": a start that failed for a
/// reason that is not the application's (the cluster's API could not be
/// reached at the create call, the pod did not start in its time, a node
/// refused it for its AppArmor profile) is no crash, also where the
/// backend could not say that nothing is left of it. It feeds no
/// crash-loop count and the space does not back off; the candidate fails
/// with the reason's own code; and the instance is stopped on the
/// backend, since a pod may remain. Mutation caught: the kind's mark not
/// read (each start then counts as `instance.exited_at_start`, and five
/// of them put the space into its crash loop).
#[tokio::test]
async fn a_start_that_failed_for_the_clusters_reasons_is_no_crash_and_is_stopped() {
    let reasons = [
        (
            ErrorCode::BackendRuntimeUnavailable,
            "backend.runtime_unavailable: the cluster's API cannot be reached",
        ),
        (
            ErrorCode::BackendNoCapacity,
            "backend.no_capacity: 0/3 nodes are available",
        ),
        (
            ErrorCode::BackendRuntimeUnavailable,
            "backend.runtime_unavailable: node n1: the AppArmor profile is not loaded",
        ),
    ];
    for (code, message) in reasons {
        let h = Hub::new();
        let app = App::request();
        for _ in 0..5 {
            h.fake.push_behaviour(Behaviour::StartFails(
                openseat_exec::error::mark_start_no_crash(Error::new(code, message)),
            ));
        }
        for bundle in ["h1", "h2", "h3", "h4", "h5"] {
            let change = h.d.set_spec(app.space, app.spec(bundle), Gate::Deploy);
            h.settle().await;
            let failure = change.wait().await.unwrap_err();
            assert_eq!(failure.code, code, "{failure:?}");
            assert_ne!(failure.reason, Some(ErrorCode::InstanceExitedAtStart));
        }
        assert!(h.events.of("instance.crashed").is_empty(), "{message}");
        assert!(h.events.of("space.crash_loop").is_empty(), "{message}");
        let failed = h.events.of("instance.start_failed");
        assert_eq!(failed.len(), 5, "{message}");
        assert!(failed.iter().all(|event| event.reason == Some(code)));
        // Each was stopped on the backend, and none is left.
        assert_eq!(h.starts(), 5, "{message}");
        assert_eq!(h.stops().len(), 5, "{message}: {:?}", h.stops());
        assert!(h.live(app.space).is_empty(), "{message}");
        h.check(app.space);
        // The space is not backing off: the next change starts and serves.
        let change = h.d.set_spec(app.space, app.spec("h6"), Gate::Deploy);
        h.settle().await;
        change.wait().await.unwrap();
        assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 1);
    }
}

/// C148(1), C149(1): while the backend's kind refuses its runtime, a
/// start it refuses on that ground made nothing: no crash at start, no
/// crash-loop count, and the candidate fails with the refusal's own code.
/// So does the start let through as the test of the refusal when it is not
/// seen: its container was stopped and removed. Once a test start is
/// seen, the same space starts. Mutation caught: the refusal unmarked
/// (each start then counts as `instance.exited_at_start`).
#[tokio::test]
async fn a_start_refused_while_the_runtime_is_refused_is_no_crash() {
    let h = Hub::new();
    let app = App::request();
    h.fake
        .set_runtime_refusal(Some("no source of liveness sees the containers"));
    for (bundle, test) in [("h1", false), ("h2", true)] {
        if test {
            openseat_exec::Backend::retry_runtime(&h.fake)
                .await
                .unwrap();
        }
        let change = h.d.set_spec(app.space, app.spec(bundle), Gate::Deploy);
        h.settle().await;
        let failure = change.wait().await.unwrap_err();
        assert_eq!(
            failure.code,
            ErrorCode::BackendRuntimeRefused,
            "{failure:?}"
        );
        assert_ne!(failure.reason, Some(ErrorCode::InstanceExitedAtStart));
        assert!(h.events.of("instance.crashed").is_empty());
        assert!(h.events.of("space.crash_loop").is_empty());
        assert!(h.live(app.space).is_empty());
        assert!(openseat_exec::Backend::runtime_refusal(&h.fake).is_some());
    }

    // An establishment does not end the refusal; a test start that is
    // seen does.
    openseat_exec::Backend::establish(&h.fake).await.unwrap();
    assert!(openseat_exec::Backend::runtime_refusal(&h.fake).is_some());
    h.fake.set_runtime_sees(true);
    openseat_exec::Backend::retry_runtime(&h.fake)
        .await
        .unwrap();
    let change = h.d.set_spec(app.space, app.spec("h3"), Gate::Deploy);
    h.settle().await;
    change.wait().await.unwrap();
    assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 1);
    assert!(openseat_exec::Backend::runtime_refusal(&h.fake).is_none());
}

/// C151(2), C152(5): a start of an instance that waited at the kind's
/// gate, beside the test of untried sources, and was refused there when
/// its wait ran out, made nothing: no crash at start, no crash-loop
/// count. No refusal stands and nothing is wrong with the backend, so a
/// deployment's candidate so refused is asked for once more, and the
/// deployment goes on when that start is made. A candidate refused so
/// twice fails with the refusal's own code. The same space starts
/// afterwards. Mutations caught: the answer of the gate unmarked (the
/// start then counts as `instance.exited_at_start`); the deployment
/// failed at the first such answer; the candidate asked for without end.
#[tokio::test]
async fn a_start_that_waited_too_long_at_the_gate_is_no_crash() {
    let h = Hub::new();
    let app = App::request();
    h.fake.hold_gate(true);
    h.fake.refuse_at_gate(1);
    let change = h.d.set_spec(app.space, app.spec("h1"), Gate::Deploy);
    for _ in 0..100_000 {
        if h.fake.gate_waiting() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(h.fake.gate_waiting(), 1, "the start waits at the gate");
    assert_eq!(h.in_state(app.space, InstanceState::Starting).len(), 1);
    assert!(h.events.of("instance.crashed").is_empty());
    // The wait runs out. The candidate is asked for once more, and
    // starts.
    h.fake.hold_gate(false);
    h.settle().await;
    change.wait().await.expect("asked once more");
    assert_eq!(h.events.of("instance.start_failed").len(), 1);
    assert!(h.events.of("instance.crashed").is_empty());
    assert!(h.events.of("space.crash_loop").is_empty());
    assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 1);

    // Refused so twice: the deployment fails, and what ran still runs.
    h.fake.refuse_at_gate(5);
    let change = h.d.set_spec(app.space, app.spec("h2"), Gate::Deploy);
    h.settle().await;
    let failure = change.wait().await.unwrap_err();
    assert_eq!(
        failure.code,
        ErrorCode::BackendRuntimeRefused,
        "{failure:?}"
    );
    assert_ne!(failure.reason, Some(ErrorCode::InstanceExitedAtStart));
    assert_eq!(h.events.of("instance.start_failed").len(), 3);
    assert!(h.events.of("instance.crashed").is_empty());
    assert!(h.events.of("space.crash_loop").is_empty());
    assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 1);
    assert!(openseat_exec::Backend::runtime_refusal(&h.fake).is_none());

    h.fake.refuse_at_gate(0);
    let change = h.d.set_spec(app.space, app.spec("h3"), Gate::Deploy);
    h.settle().await;
    change.wait().await.unwrap();
}

/// C153: while a change's instance is asked for once more after a wait
/// at the gate that ran out, those who wait for the space keep waiting,
/// and are served by the instance that then starts. Mutation caught:
/// the waiters refused at the first answer, with a refusal for a start
/// that then succeeds.
#[tokio::test]
async fn those_who_wait_are_not_refused_while_the_candidate_is_asked_again() {
    let h = Hub::new();
    let app = App::request();
    h.d.set_spec(app.space, app.spec("h1"), Gate::Deploy)
        .wait()
        .await
        .unwrap();
    // A forced change: what ran is stopped, and the space waits for the
    // change's instance.
    h.fake.hold_gate(true);
    h.fake.refuse_at_gate(1);
    let change = h.d.set_spec(app.space, app.spec("h2"), Gate::Force);
    for _ in 0..100_000 {
        if h.fake.gate_waiting() == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(h.fake.gate_waiting(), 1, "the start waits at the gate");
    let d = h.d.clone();
    let space = app.space;
    let held = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    // The gate is held by yields, so the dispatcher does not settle.
    for _ in 0..1000 {
        tokio::task::yield_now().await;
    }
    assert!(!held.is_finished(), "the request waits for the instance");
    h.fake.hold_gate(false);
    h.settle().await;
    change.wait().await.expect("asked once more");
    assert_eq!(h.events.of("instance.start_failed").len(), 1);
    let answer = held.await.unwrap();
    let lease = answer.lease().expect("the one who waited is served");
    h.d.release(lease);
}

#[tokio::test]
async fn a_ready_instance_drains_when_its_spec_is_no_longer_wanted() {
    let h = Hub::new();
    let app = App::session();
    let old = deployed(&h, &app, "h1").await;
    let browser = Browser::new();
    open_session(&h, &app, &browser).await;

    let change = h.d.set_spec(app.space, app.spec("h2"), Gate::ReadyFirst);
    h.settle().await;
    change.wait().await.unwrap();
    assert_eq!(h.state_of(app.space, &old), Some(InstanceState::Draining));
    assert_eq!(
        h.events.last_cause("instance.draining").as_deref(),
        Some("spec_changed")
    );
    let ready = h.in_state(app.space, InstanceState::Ready);
    assert_eq!(ready.len(), 1);
    assert_ne!(ready[0], old);
    let status = h.d.status(app.space).unwrap();
    assert_eq!(status.spec_hash.as_deref(), Some("h2"));
    let old_status = status.instances.iter().find(|i| i.id == old).unwrap();
    assert!(!old_status.spec_current);
    h.check(app.space);
}

#[tokio::test]
async fn a_ready_instance_drains_when_it_is_idle_and_no_longer_needed() {
    let h = Hub::new();
    let app = App::request().tune(|s| {
        s.capacity.idle_timeout = Some(units::Duration::from_mins(5));
    });
    let instance = deployed(&h, &app, "h1").await;
    let lease = h.lease(app.space, Request::held()).await;
    h.run(mins(6)).await;
    assert_eq!(
        h.state_of(app.space, &instance),
        Some(InstanceState::Ready),
        "an instance with a slot in use is not idle"
    );
    drop(lease);
    h.settle().await;
    h.run(mins(5) - secs(1)).await;
    assert_eq!(h.state_of(app.space, &instance), Some(InstanceState::Ready));
    h.run(secs(1)).await;
    assert_eq!(
        h.state_of(app.space, &instance),
        Some(InstanceState::Exited)
    );
    assert_eq!(
        h.events.last_cause("instance.draining").as_deref(),
        Some("idle")
    );
    assert_eq!(h.d.status(app.space).unwrap().state, SpaceState::Idle);
}

#[tokio::test]
async fn a_ready_instance_drains_at_its_maximum_lifetime_and_is_replaced() {
    let h = Hub::new();
    let app = App::session().tune(|s| {
        s.capacity.min_instances = Some(1);
        s.capacity.max_lifetime = Some(units::Duration::from_mins(60));
    });
    let first = deployed(&h, &app, "h1").await;
    let browser = Browser::new();
    let (_, routing) = open_session(&h, &app, &browser).await;
    let socket = h
        .lease(app.space, browser.with_cookie(&routing).websocket())
        .await;

    h.run(mins(60) - secs(1)).await;
    assert_eq!(h.state_of(app.space, &first), Some(InstanceState::Ready));
    h.run(secs(1)).await;
    assert_eq!(h.state_of(app.space, &first), Some(InstanceState::Draining));
    assert_eq!(
        h.events.last_cause("instance.draining").as_deref(),
        Some("max_lifetime")
    );
    // The scaler sees one instance fewer than it wants and starts one.
    let ready = h.in_state(app.space, InstanceState::Ready);
    assert_eq!(ready.len(), 1);
    assert_ne!(ready[0], first);
    drop(socket);
}

#[tokio::test]
async fn a_ready_instance_whose_process_exits_has_crashed_and_is_replaced() {
    let h = Hub::new();
    let app = App::session().tune(|s| s.capacity.min_instances = Some(1));
    let first = deployed(&h, &app, "h1").await;
    let browser = Browser::new();
    let (_, routing) = open_session(&h, &app, &browser).await;

    assert!(h.fake.kill(&InstanceRef::new(first.clone()), 1));
    h.run(secs(1)).await;
    assert_eq!(h.state_of(app.space, &first), Some(InstanceState::Crashed));
    assert_eq!(
        h.events.last_cause("instance.crashed").as_deref(),
        Some("exited")
    );
    // A crashed instance is not restarted in place: another one starts.
    let ready = h.in_state(app.space, InstanceState::Ready);
    assert_eq!(ready.len(), 1);
    assert_ne!(ready[0], first);
    // Its sessions closed with it; the cookie now begins a new session.
    let again = h.lease(app.space, browser.with_cookie(&routing)).await;
    assert_eq!(again.instance_id(), &ready[0]);
    assert!(again.routing_value().is_some());
    h.check(app.space);
}

#[tokio::test]
async fn a_ready_instance_that_fails_its_health_check_often_enough_has_crashed() {
    let h = Hub::new();
    let app = App::request().tune(|s| {
        s.capacity.min_instances = Some(1);
        s.capacity.health_failures = Some(3);
    });
    let first = deployed(&h, &app, "h1").await;
    use std::sync::atomic::Ordering;

    // Two failures and a success: the count starts again.
    h.backend.status_fails.store(true, Ordering::SeqCst);
    h.run(secs(2)).await;
    h.backend.status_fails.store(false, Ordering::SeqCst);
    h.run(secs(1)).await;
    assert_eq!(h.state_of(app.space, &first), Some(InstanceState::Ready));

    h.backend.status_fails.store(true, Ordering::SeqCst);
    h.run(secs(2)).await;
    assert_eq!(h.state_of(app.space, &first), Some(InstanceState::Ready));
    h.run(secs(1)).await;
    assert_eq!(h.state_of(app.space, &first), Some(InstanceState::Crashed));
    assert_eq!(
        h.events.last_cause("instance.crashed").as_deref(),
        Some("unhealthy")
    );
    h.backend.status_fails.store(false, Ordering::SeqCst);
    h.run(secs(1)).await;
    assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 1);
}

#[tokio::test]
async fn a_draining_instance_stops_when_its_last_slot_is_free() {
    let h = Hub::new();
    let app = App::session();
    let old = deployed(&h, &app, "h1").await;
    let browser = Browser::new();
    let (_, routing) = open_session(&h, &app, &browser).await;
    h.d.set_spec(app.space, app.spec("h2"), Gate::ReadyFirst);
    h.settle().await;
    h.run(mins(1)).await;
    assert_eq!(h.state_of(app.space, &old), Some(InstanceState::Draining));

    assert!(h.d.end_session(app.space, &routing));
    h.settle().await;
    assert_eq!(h.state_of(app.space, &old), Some(InstanceState::Exited));
    assert_eq!(
        h.events.last_cause("instance.stopping").as_deref(),
        Some("drained")
    );
}

#[tokio::test]
async fn a_draining_instance_stops_when_the_drain_timeout_passes() {
    let h = Hub::new();
    let app = App::session().tune(|s| {
        s.capacity.drain_timeout = Some(units::Duration::from_mins(10));
    });
    let old = deployed(&h, &app, "h1").await;
    let browser = Browser::new();
    let (_, routing) = open_session(&h, &app, &browser).await;
    // An open WebSocket keeps the session, and so the slot, for good.
    let socket = h
        .lease(app.space, browser.with_cookie(&routing).websocket())
        .await;
    h.d.set_spec(app.space, app.spec("h2"), Gate::ReadyFirst);
    h.settle().await;

    h.run(mins(10) - secs(1)).await;
    assert_eq!(h.state_of(app.space, &old), Some(InstanceState::Draining));
    h.run(secs(1)).await;
    assert_eq!(h.state_of(app.space, &old), Some(InstanceState::Exited));
    assert_eq!(
        h.events.last_cause("instance.stopping").as_deref(),
        Some("drain_timeout")
    );
    // Giving back a lease of an instance that has ended does nothing.
    h.d.activity(&socket);
    h.d.release(socket);
    h.settle().await;
    h.check(app.space);
}

#[tokio::test]
async fn a_stopping_instance_is_stopped_with_the_stop_grace_and_has_then_exited() {
    let h = Hub::new();
    let app = App::request().tune(|s| {
        s.capacity.stop_grace = Some(units::Duration::from_secs(7));
    });
    let instance = deployed(&h, &app, "h1").await;
    h.d.stop_instance(app.space, &instance).unwrap();
    h.settle().await;
    assert_eq!(h.stops(), vec![(instance.clone(), secs(7))]);
    assert_eq!(
        h.state_of(app.space, &instance),
        Some(InstanceState::Exited)
    );
    assert_eq!(h.events.count("instance.stopping"), 1);
    assert_eq!(
        h.events.last_reason("instance.exited"),
        Some(ErrorCode::InstanceStopped)
    );
    assert_eq!(h.fake.instance_count(), 0);
    // There is nothing left to stop.
    let again = h.d.stop_instance(app.space, &instance).unwrap_err();
    assert_eq!(again.code, ErrorCode::RequestNotFound);
    assert!(h.d.stop_instance(SpaceId::new(), &instance).is_err());
}

#[tokio::test]
async fn a_stop_that_fails_is_tried_again() {
    let h = Hub::new();
    let app = App::request();
    let instance = deployed(&h, &app, "h1").await;
    use std::sync::atomic::Ordering;
    h.backend.stop_fails.store(true, Ordering::SeqCst);
    h.d.stop_instance(app.space, &instance).unwrap();
    h.run(secs(3)).await;
    assert_eq!(
        h.state_of(app.space, &instance),
        Some(InstanceState::Stopping)
    );
    assert_eq!(h.fake.instance_count(), 1);
    h.backend.stop_fails.store(false, Ordering::SeqCst);
    h.run(secs(5)).await;
    assert_eq!(
        h.state_of(app.space, &instance),
        Some(InstanceState::Exited)
    );
    assert_eq!(h.fake.instance_count(), 0);
}

#[tokio::test]
async fn an_instance_the_backend_no_longer_reports_is_lost() {
    let h = Hub::new();
    let app = App::session();
    let instance = deployed(&h, &app, "h1").await;
    let browser = Browser::new();
    let (_, routing) = open_session(&h, &app, &browser).await;

    // The workload vanishes behind the Hub's back.
    use openseat_exec::Backend;
    h.fake
        .stop(&InstanceRef::new(instance.clone()), Duration::ZERO)
        .await
        .unwrap();
    h.run(secs(1)).await;
    assert_eq!(h.state_of(app.space, &instance), Some(InstanceState::Lost));
    assert_eq!(
        h.events.last_reason("instance.lost"),
        Some(ErrorCode::InstanceLost)
    );
    assert_eq!(h.d.host_instances(), 0);
    assert_eq!(h.d.status(app.space).unwrap().sessions, 0);

    // The browser's next page request starts an instance again.
    let answer = h.d.acquire(app.space, browser.with_cookie(&routing)).await;
    assert!(matches!(answer, Acquired::Wait(_)), "{answer:?}");
    h.settle().await;
    let lease = h.lease(app.space, browser.with_cookie(&routing)).await;
    assert_ne!(lease.instance_id(), &instance);
}

// ---------------------------------------------------------------------
// The routing session, row by row.

#[tokio::test]
async fn a_provisional_session_becomes_active_when_it_opens_a_websocket() {
    let h = Hub::new();
    let app = App::session();
    deployed(&h, &app, "h1").await;
    let browser = Browser::new();
    let first = h.lease(app.space, browser.page()).await;
    let routing = first.routing_value().unwrap().to_owned();
    drop(first);
    let socket = h
        .lease(app.space, browser.with_cookie(&routing).websocket())
        .await;
    // Far beyond both the confirm and the idle timeout: the open
    // WebSocket keeps the session.
    h.run(mins(40)).await;
    let status = h.d.status(app.space).unwrap();
    assert_eq!((status.sessions, status.slots_in_use), (1, 1));
    drop(socket);
    h.check(app.space);
}

#[tokio::test]
async fn a_provisional_session_that_is_not_confirmed_in_time_closes() {
    let h = Hub::new();
    let app = App::session().tune(|s| {
        s.session.session_confirm_timeout = Some(units::Duration::from_secs(60));
    });
    deployed(&h, &app, "h1").await;
    // A client without a cookie jar: every request begins a session.
    let first = h.lease(app.space, Request::held()).await;
    let routing = first.routing_value().unwrap().to_owned();
    drop(first);
    assert_eq!(h.d.status(app.space).unwrap().slots_in_use, 1);
    h.run(secs(59)).await;
    assert_eq!(h.d.status(app.space).unwrap().slots_in_use, 1);
    h.run(secs(1)).await;
    let status = h.d.status(app.space).unwrap();
    assert_eq!((status.sessions, status.slots_in_use), (0, 0));
    // The cookie of a closed session is ignored: a new session begins.
    let again = h
        .lease(app.space, Request::held().routing(routing.clone()))
        .await;
    assert!(again.routing_value().is_some_and(|new| new != routing));
    h.check(app.space);
}

#[tokio::test]
async fn an_active_session_without_activity_closes_after_the_idle_timeout() {
    let h = Hub::new();
    let app = App::session().tune(|s| {
        s.session.session_idle_timeout = Some(units::Duration::from_mins(15));
        s.capacity.idle_timeout = Some(units::Duration::from_mins(60));
    });
    deployed(&h, &app, "h1").await;
    let browser = Browser::new();
    let (_, routing) = open_session(&h, &app, &browser).await;

    // A WebSocket with traffic keeps the session beyond the timeout.
    let socket = h
        .lease(app.space, browser.with_cookie(&routing).websocket())
        .await;
    h.run(mins(14)).await;
    h.d.activity(&socket);
    h.run(mins(14)).await;
    drop(socket);
    h.settle().await;

    h.run(mins(15) - secs(1)).await;
    assert_eq!(h.d.status(app.space).unwrap().sessions, 1);
    h.run(secs(1)).await;
    let status = h.d.status(app.space).unwrap();
    assert_eq!((status.sessions, status.slots_in_use), (0, 0));
}

#[tokio::test]
async fn a_session_closes_when_its_instance_stops_serving() {
    let h = Hub::new();
    let app = App::session().tune(|s| s.capacity.min_instances = Some(1));
    let instance = deployed(&h, &app, "h1").await;
    let browser = Browser::new();
    let (_, routing) = open_session(&h, &app, &browser).await;
    h.d.stop_instance(app.space, &instance).unwrap();
    h.settle().await;
    assert_eq!(h.d.status(app.space).unwrap().sessions, 0);
    assert!(
        !h.d.end_session(app.space, &routing),
        "it has closed already"
    );
    let lease = h.lease(app.space, browser.with_cookie(&routing)).await;
    assert_ne!(lease.instance_id(), &instance);
    assert!(lease.routing_value().is_some());
}

// ---------------------------------------------------------------------
// The user journeys.

#[tokio::test]
async fn journey_1_a_first_deployment_starts_one_instance_and_serves() {
    let h = Hub::new();
    let app = App::session();
    assert_eq!(h.d.status(app.space), None);
    let nobody = h.d.acquire(app.space, Request::page()).await;
    assert_eq!(nobody.refused(), Some(ErrorCode::SpaceNotDeployed));

    let instance = deployed(&h, &app, "h1").await;
    let status = h.d.status(app.space).unwrap();
    assert_eq!(status.state, SpaceState::Serving);
    assert_eq!(status.version_id, Some(app.version));
    assert_eq!(status.instances[0].version, Some(1));
    assert!(status.instances[0].spec_current);
    assert_eq!(status.instances[0].slots, 5);
    assert_eq!(status.slots_total, 5);

    let browser = Browser::new();
    let lease = h.lease(app.space, browser.page()).await;
    assert_eq!(lease.instance_id(), &instance);
    assert_eq!(lease.instance(), &InstanceRef::new(instance));
    assert_eq!(lease.space(), app.space);
    assert_eq!(lease.version_id(), app.version);
    assert!(lease.routing_value().is_some());
    assert!(format!("{lease:?}").contains("new_session: true"));
    assert_eq!(h.d.spaces(), vec![app.space]);
}

#[tokio::test]
async fn journey_2_a_failed_deployment_leaves_the_old_version_serving() {
    let h = Hub::new();
    let app = App::session();
    let old = deployed(&h, &app, "h1").await;
    let browser = Browser::new();
    let (_, routing) = open_session(&h, &app, &browser).await;

    let mut next = app.clone();
    next.version = VersionId::new();
    h.fake.push_behaviour(Behaviour::ExitsAtStart { code: 1 });
    let change = h.d.set_spec(app.space, next.spec("h2"), Gate::Deploy);
    h.settle().await;
    let failure = change.wait().await.unwrap_err();
    assert_eq!(failure.code, ErrorCode::SettingsNewSpecNotReady);
    assert_eq!(failure.reason, Some(ErrorCode::InstanceExitedAtStart));
    assert!(failure.instance.is_some());
    assert!(failure.message.contains("what ran before still runs"));

    let status = h.d.status(app.space).unwrap();
    assert_eq!(status.spec_hash.as_deref(), Some("h1"));
    assert_eq!(status.version_id, Some(app.version));
    assert_eq!(status.state, SpaceState::Serving);
    assert!(!status.changing);
    assert_eq!(h.state_of(app.space, &old), Some(InstanceState::Ready));
    // The session was not interrupted.
    let lease = h.lease(app.space, browser.with_cookie(&routing)).await;
    assert_eq!(lease.instance_id(), &old);
    assert_eq!(lease.routing_value(), None);
    // One failed start of a new spec is not a crash of the space.
    assert_eq!(h.events.count("space.crash_loop"), 0);
}

#[tokio::test]
async fn journey_3_one_instance_per_session_with_two_kept_spare() {
    let h = Hub::new();
    let app = App::session().tune(|s| {
        s.capacity.slots_per_instance = Some(1);
        s.capacity.max_instances = Some(20);
        s.capacity.spare_slots = Some(2);
        s.capacity.idle_timeout = Some(units::Duration::from_mins(5));
        s.session.session_idle_timeout = Some(units::Duration::from_mins(60));
    });
    // Nothing runs yet, so the change itself starts nothing; the scaler
    // then keeps two idle instances started.
    h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst)
        .wait()
        .await
        .unwrap();
    h.settle().await;
    assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 2);

    let mut used = HashSet::new();
    let mut cookies = Vec::new();
    for n in 1..=20usize {
        let browser = Browser::new();
        // No session waits for a start: a spare instance is ready.
        let (instance, routing) = open_session(&h, &app, &browser).await;
        assert!(
            used.insert(instance),
            "session {n} has an instance of its own"
        );
        cookies.push(routing);
        h.settle().await;
        let expected = (n + 2).min(20);
        assert_eq!(h.live(app.space).len(), expected, "after session {n}");
    }
    assert_eq!(h.starts(), 20);

    // The twenty-first sees the "at capacity" page; an API client gets
    // 503 once it has waited.
    let late = Browser::new();
    let page = h.d.acquire(app.space, late.page()).await;
    assert_eq!(page.refused(), Some(ErrorCode::SpaceAtCapacity));
    assert_eq!(h.d.status(app.space).unwrap().state, SpaceState::AtCapacity);

    // An instance stops when it has had no session for `idle_timeout`.
    for routing in cookies.iter().take(3) {
        assert!(h.d.end_session(app.space, routing));
    }
    h.settle().await;
    h.run(mins(5) - secs(1)).await;
    assert_eq!(h.live(app.space).len(), 20);
    h.run(secs(1)).await;
    // Seventeen sessions and two spare slots: nineteen instances.
    assert_eq!(h.live(app.space).len(), 19);
    assert_eq!(h.starts(), 20);
    h.check(app.space);
}

#[tokio::test]
async fn journey_5_a_restarted_hub_adopts_instances_and_keeps_sessions_in_place() {
    let h = Hub::new();
    let app = App::session().tune(|s| {
        s.capacity.slots_per_instance = Some(2);
        s.capacity.spare_slots = Some(1);
        s.capacity.idle_timeout = Some(units::Duration::from_mins(5));
    });
    deployed(&h, &app, "h1").await;
    let anna = Browser::new();
    let ben = Browser::new();
    let cleo = Browser::new();
    let (anna_at, anna_cookie) = open_session(&h, &app, &anna).await;
    let (ben_at, ben_cookie) = open_session(&h, &app, &ben).await;
    h.settle().await;
    let (cleo_at, cleo_cookie) = open_session(&h, &app, &cleo).await;
    h.settle().await;
    assert_eq!(anna_at, ben_at, "`pack` fills the first instance");
    assert_ne!(cleo_at, anna_at);
    let before = h.fake.instance_count();

    // The Hub stops. Its instances keep running.
    h.d.shutdown();
    h.settle().await;
    assert_eq!(h.fake.instance_count(), before);
    assert!(h.stops().is_empty());
    let down = h.d.acquire(app.space, anna.with_cookie(&anna_cookie)).await;
    assert_eq!(down.refused(), Some(ErrorCode::SpaceAtCapacity));
    h.clock.advance(secs(20));

    // Strangers in the backend: one without metadata, one of a space the
    // database no longer has, one that has exited, and one of a spec the
    // space no longer wants.
    let stray = InstanceRef::new(InstanceId::new());
    h.fake.insert_existing(&stray, None);
    let orphan = InstanceRef::new(InstanceId::new());
    let metadata = |instance: &InstanceRef, space: SpaceId, hash: &str| InstanceMetadata {
        instance_id: instance.instance_id.clone(),
        space_id: space,
        version_id: app.version,
        spec_hash: hash.to_owned(),
        started_at: 1_700_000_000_000,
        user_id: None,
    };
    h.fake
        .insert_existing(&orphan, Some(metadata(&orphan, SpaceId::new(), "h1")));
    let dead = InstanceRef::new(InstanceId::new());
    h.fake
        .insert_existing(&dead, Some(metadata(&dead, app.space, "h1")));
    h.fake.kill(&dead, 1);
    let outdated = InstanceRef::new(InstanceId::new());
    h.fake
        .insert_existing(&outdated, Some(metadata(&outdated, app.space, "h0")));

    // A new Hub process over the same backend.
    let h2 = Hub::over(
        h.backend.clone(),
        h.clock.clone(),
        DispatchOptions::default(),
    );
    let report = h2.d.adopt(vec![(app.space, app.spec("h1"))]).await.unwrap();
    h2.settle().await;
    assert_eq!(report.spaces, 1);
    assert_eq!(report.ready.len(), before);
    assert!(report.ready.contains(&anna_at) && report.ready.contains(&cleo_at));
    assert!(report.starting.is_empty());
    assert_eq!(report.draining, vec![outdated.instance_id.clone()]);
    let mut stopped = report.stopped.clone();
    stopped.sort_by_key(|(_, why)| *why);
    assert_eq!(
        stopped.iter().map(|(_, why)| *why).collect::<Vec<_>>(),
        vec!["exited", "metadata_unreadable", "space_unknown"]
    );
    assert_eq!(h2.events.count("instance.adopted"), before + 1);
    assert_eq!(h2.starts(), h.starts(), "nothing new was started");
    // Slot use starts empty.
    let status = h2.d.status(app.space).unwrap();
    assert_eq!((status.sessions, status.slots_in_use), (0, 0));
    assert_eq!(status.state, SpaceState::Serving);
    assert_eq!(h2.d.host_instances(), before as u64 + 1);

    // Browsers that return are sent to the instance they were on, and are
    // counted again.
    let lease = h2.lease(app.space, cleo.with_cookie(&cleo_cookie)).await;
    assert_eq!(lease.instance_id(), &cleo_at);
    assert_eq!(lease.routing_value(), None, "the cookie stays as it is");
    drop(lease);
    for (browser, cookie) in [(&anna, &anna_cookie), (&ben, &ben_cookie)] {
        let lease = h2.lease(app.space, browser.with_cookie(cookie)).await;
        assert_eq!(lease.instance_id(), &anna_at);
    }
    let status = h2.d.status(app.space).unwrap();
    assert_eq!((status.sessions, status.slots_in_use), (3, 3));
    h2.check(app.space);

    // A session that ends after the restart is not counted a second time
    // when its cookie shows up again.
    assert!(h2.d.end_session(app.space, &ben_cookie));
    let again = h2.lease(app.space, ben.with_cookie(&ben_cookie)).await;
    assert!(again.routing_value().is_some(), "a new session");
    drop(again);

    // The instance of the unwanted spec drains: it is kept for
    // `idle_timeout` so that its sessions can return, and then stopped.
    assert_eq!(
        h2.state_of(app.space, &outdated.instance_id),
        Some(InstanceState::Draining)
    );
    h2.run(mins(5)).await;
    assert_eq!(
        h2.state_of(app.space, &outdated.instance_id),
        Some(InstanceState::Exited)
    );
    h2.check(app.space);
}

#[tokio::test]
async fn an_adopted_instance_may_briefly_hold_more_sessions_than_it_has_slots() {
    let h = Hub::new();
    let app = App::session().tune(|s| {
        s.capacity.slots_per_instance = Some(1);
        s.capacity.max_instances = Some(1);
    });
    let instance = deployed(&h, &app, "h1").await;
    let anna = Browser::new();
    let (_, cookie) = open_session(&h, &app, &anna).await;
    h.d.shutdown();
    h.clock.advance(secs(1));

    let h2 = Hub::over(
        h.backend.clone(),
        h.clock.clone(),
        DispatchOptions::default(),
    );
    h2.d.adopt(vec![(app.space, app.spec("h1"))]).await.unwrap();
    h2.settle().await;
    // Until Anna returns, the instance looks empty and takes Ben.
    let ben = Browser::new();
    let (ben_at, _) = open_session(&h2, &app, &ben).await;
    assert_eq!(ben_at, instance);
    let lease = h2.lease(app.space, anna.with_cookie(&cookie)).await;
    assert_eq!(lease.instance_id(), &instance);
    let status = h2.d.status(app.space).unwrap();
    assert_eq!((status.slots_in_use, status.slots_total), (2, 1));
    h2.check(app.space);
}

#[tokio::test]
async fn an_adopted_instance_that_fails_its_check_is_checked_again() {
    let h = Hub::new();
    let app = App::request().tune(|s| {
        s.capacity.startup_timeout = Some(units::Duration::from_secs(10));
    });
    // Ready for the first Hub after one failed check; the second Hub's
    // one check at adoption therefore passes only on the fake's third
    // probe.
    h.fake.push_behaviour(Behaviour::ReadyAfterProbes(2));
    let change = h.d.set_spec(app.space, app.spec("h1"), Gate::Deploy);
    h.settle().await;
    h.d.shutdown();
    drop(change);

    let h2 = Hub::over(
        h.backend.clone(),
        h.clock.clone(),
        DispatchOptions::default(),
    );
    // The first Hub made one probe; adoption makes the second, which
    // still fails.
    let report = h2.d.adopt(vec![(app.space, app.spec("h1"))]).await.unwrap();
    assert_eq!((report.ready.len(), report.starting.len()), (0, 1));
    h2.settle().await;
    assert_eq!(
        h2.in_state(app.space, InstanceState::Ready),
        report.starting
    );
    assert_eq!(h2.starts(), 1);
}

#[tokio::test]
async fn journey_7_a_space_scaled_to_zero_starts_on_the_first_request() {
    let h = Hub::new();
    let app = App::session();
    h.fake.set_behaviour(Behaviour::ReadyAfterProbes(3));
    h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst)
        .wait()
        .await
        .unwrap();
    h.settle().await;
    assert_eq!(h.d.status(app.space).unwrap().state, SpaceState::Idle);
    assert_eq!(h.starts(), 0);

    // A browser gets the starting page at once, and an instance starts.
    let browser = Browser::new();
    let answer = h.d.acquire(app.space, browser.page()).await;
    let Acquired::Wait(wait) = answer else {
        panic!("expected the starting page, got {answer:?}");
    };
    assert_eq!(wait.retry_after, secs(2));
    h.settle().await;
    assert_eq!(h.starts(), 1);
    assert_eq!(h.d.status(app.space).unwrap().waiting, 1);
    // The page reloads itself; that does not start more instances.
    for _ in 0..2 {
        h.advance(secs(1)).await;
        let answer = h.d.acquire(app.space, browser.page()).await;
        assert!(matches!(answer, Acquired::Wait(_)), "{answer:?}");
    }
    h.advance(secs(1)).await;
    let lease = h.lease(app.space, browser.page()).await;
    assert!(lease.routing_value().is_some());
    assert_eq!(h.starts(), 1);
    assert_eq!(h.d.status(app.space).unwrap().waiting, 0);
}

#[tokio::test]
async fn journey_7_an_api_client_is_held_until_the_instance_is_ready() {
    let h = Hub::new();
    let app = App::request();
    h.fake.set_behaviour(Behaviour::ReadyAfterProbes(3));
    h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst);
    h.settle().await;

    let d = h.d.clone();
    let space = app.space;
    let held = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    h.settle().await;
    assert_eq!(h.starts(), 1);
    h.run(secs(2)).await;
    assert!(!held.is_finished(), "the instance is not ready yet");
    h.run(secs(1)).await;
    let answer = held.await.unwrap();
    let lease = answer.lease().expect("the held request gets its slot");
    assert_eq!(h.d.status(app.space).unwrap().slots_in_use, 1);
    h.d.release(lease);
    h.settle().await;
    assert_eq!(h.d.status(app.space).unwrap().slots_in_use, 0);
}

#[tokio::test]
async fn journey_7_an_api_client_gets_503_when_the_wait_timeout_passes() {
    let h = Hub::new();
    let app = App::request().tune(|s| {
        s.capacity.wait_timeout = Some(units::Duration::from_secs(30));
    });
    h.fake.set_behaviour(Behaviour::NeverReady);
    h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst);
    h.settle().await;

    let d = h.d.clone();
    let space = app.space;
    let held = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    h.settle().await;
    h.run(secs(29)).await;
    assert!(!held.is_finished(), "a timeout does not fire early");
    h.run(secs(1)).await;
    assert!(
        held.is_finished(),
        "a timeout fires within a second of its value"
    );
    let Acquired::AtCapacity(refusal) = held.await.unwrap() else {
        panic!("expected a refusal");
    };
    assert_eq!(refusal.code, ErrorCode::SpaceAtCapacity);
    assert_eq!(refusal.retry_after, secs(10));
    let error = refusal.into_error();
    assert_eq!(error.code.http_status(), Some(503));
    assert_eq!(h.d.status(app.space).unwrap().waiting, 0);
}

#[tokio::test]
async fn journey_8_a_change_that_breaks_the_application_is_not_rolled_out() {
    let h = Hub::new();
    let app = App::session().tune(|s| {
        s.capacity.startup_timeout = Some(units::Duration::from_secs(30));
    });
    let old = deployed(&h, &app, "secret-1").await;
    let browser = Browser::new();
    let (_, routing) = open_session(&h, &app, &browser).await;

    // The new secret makes the application hang at start.
    h.fake.push_behaviour(Behaviour::NeverReady);
    let change =
        h.d.set_spec(app.space, app.spec("secret-2"), Gate::ReadyFirst);
    h.settle().await;
    assert!(h.d.status(app.space).unwrap().changing);
    let candidate = h.in_state(app.space, InstanceState::Starting)[0].clone();
    let candidate_ref = InstanceRef::new(candidate.clone());
    h.fake.log(&candidate_ref, "connecting to the database");
    h.fake
        .log(&candidate_ref, "error: password authentication failed");

    // While it is tried, the existing instance serves with the old value.
    h.run(secs(15)).await;
    let lease = h.lease(app.space, browser.with_cookie(&routing)).await;
    assert_eq!(lease.instance_id(), &old);
    drop(lease);
    let newcomer = h.lease(app.space, Browser::new().page()).await;
    assert_eq!(newcomer.instance_id(), &old);
    drop(newcomer);

    h.run(secs(15)).await;
    let failure = change.wait().await.unwrap_err();
    assert_eq!(failure.code, ErrorCode::SettingsNewSpecNotReady);
    assert_eq!(failure.reason, Some(ErrorCode::InstanceReadinessTimeout));
    assert_eq!(failure.instance, Some(candidate.clone()));
    assert_eq!(
        failure.output,
        vec![
            "connecting to the database".to_owned(),
            "error: password authentication failed".to_owned()
        ]
    );
    let error = failure.into_error();
    assert_eq!(error.code, ErrorCode::SettingsNewSpecNotReady);
    assert_eq!(
        error.detail.unwrap()["reason"],
        "instance.readiness_timeout"
    );

    assert_eq!(h.state_of(app.space, &old), Some(InstanceState::Ready));
    assert_eq!(
        h.d.status(app.space).unwrap().spec_hash.as_deref(),
        Some("secret-1")
    );
    assert_eq!(
        h.stops()
            .iter()
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>(),
        vec![candidate]
    );
    h.check(app.space);
}

// ---------------------------------------------------------------------
// Capacity.

#[tokio::test]
async fn a_burst_starts_no_more_instances_than_it_needs() {
    let h = Hub::new();
    let app = App::request().tune(|s| {
        s.capacity.slots_per_instance = Some(5);
        s.capacity.max_instances = Some(10);
    });
    h.fake.set_behaviour(Behaviour::ReadyAfterProbes(2));
    h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst);
    h.settle().await;

    let mut held = Vec::new();
    for _ in 0..10 {
        let d = h.d.clone();
        let space = app.space;
        held.push(tokio::spawn(async move {
            d.acquire(space, Request::held()).await
        }));
    }
    h.settle().await;
    assert_eq!(h.d.status(app.space).unwrap().waiting, 10);
    assert_eq!(
        h.starts(),
        2,
        "ten requests need two instances of five slots"
    );
    // Starting instances count as "have": later passes start no more.
    h.run(secs(2)).await;
    assert_eq!(h.starts(), 2);
    let mut leases = Vec::new();
    for task in held {
        leases.push(
            task.await
                .unwrap()
                .lease()
                .expect("every request gets a slot"),
        );
    }
    let status = h.d.status(app.space).unwrap();
    assert_eq!(
        (status.slots_in_use, status.slots_total, status.waiting),
        (10, 10, 0)
    );
    h.check(app.space);
    drop(leases);
    h.settle().await;
    assert_eq!(h.d.status(app.space).unwrap().slots_in_use, 0);
}

#[tokio::test]
async fn a_space_scales_to_zero_and_back() {
    let h = Hub::new();
    let app = App::request().tune(|s| {
        s.capacity.idle_timeout = Some(units::Duration::from_mins(5));
    });
    let first = deployed(&h, &app, "h1").await;
    let lease = h.lease(app.space, Request::held()).await;
    drop(lease);
    h.settle().await;
    h.run(mins(5)).await;
    assert_eq!(h.fake.instance_count(), 0);
    assert!(h.live(app.space).is_empty());
    assert_eq!(h.d.status(app.space).unwrap().state, SpaceState::Idle);
    assert_eq!(h.d.host_instances(), 0);

    let d = h.d.clone();
    let space = app.space;
    let held = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    h.settle().await;
    let lease = held.await.unwrap().lease().expect("a new instance serves");
    assert_ne!(lease.instance_id(), &first);
    assert_eq!(h.starts(), 2);
}

#[tokio::test]
async fn the_minimum_is_kept_running_without_traffic() {
    let h = Hub::new();
    let app = App::request().tune(|s| {
        s.capacity.min_instances = Some(2);
        s.capacity.idle_timeout = Some(units::Duration::from_mins(1));
    });
    h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst);
    h.settle().await;
    assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 2);
    h.run(mins(10)).await;
    assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 2);
    assert_eq!(h.starts(), 2);
}

#[tokio::test]
async fn pack_fills_one_instance_and_spread_uses_the_emptiest() {
    for (assignment, expect_same) in [(Assignment::Pack, true), (Assignment::Spread, false)] {
        let h = Hub::new();
        let app = App::session().tune(|s| {
            s.capacity.min_instances = Some(2);
            s.capacity.assignment = Some(assignment);
        });
        h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst);
        h.settle().await;
        let (first, _) = open_session(&h, &app, &Browser::new()).await;
        let (second, _) = open_session(&h, &app, &Browser::new()).await;
        assert_eq!(first == second, expect_same, "{assignment:?}");
    }
}

#[tokio::test]
async fn a_request_goes_to_the_instance_with_the_most_free_slots() {
    let h = Hub::new();
    let app = App::request().tune(|s| s.capacity.min_instances = Some(2));
    h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst);
    h.settle().await;
    let a = h.lease(app.space, Request::held()).await;
    let b = h.lease(app.space, Request::held()).await;
    let c = h.lease(app.space, Request::held()).await;
    assert_ne!(a.instance_id(), b.instance_id());
    assert_eq!(
        a.routing_value(),
        None,
        "request units have no routing value"
    );
    // One instance now has two requests and the other one.
    assert_eq!(
        c.instance_id(),
        a.instance_id(),
        "a tie goes to the older instance"
    );
    let d = h.lease(app.space, Request::held().websocket()).await;
    assert_eq!(d.instance_id(), b.instance_id(), "the emptier instance");
    h.check(app.space);
}

#[tokio::test]
async fn the_wait_queue_takes_no_more_than_its_limit_and_serves_in_order() {
    let h = Hub::new();
    let app = App::request().tune(|s| {
        s.capacity.slots_per_instance = Some(1);
        s.capacity.max_instances = Some(1);
        s.capacity.wait_limit = Some(2);
    });
    deployed(&h, &app, "h1").await;
    let busy = h.lease(app.space, Request::held()).await;

    let mut waiting = Vec::new();
    for _ in 0..2 {
        let d = h.d.clone();
        let space = app.space;
        waiting.push(tokio::spawn(async move {
            d.acquire(space, Request::held()).await
        }));
        h.settle().await;
    }
    assert_eq!(h.d.status(app.space).unwrap().waiting, 2);
    // The queue is full: the third is refused at once, without waiting.
    let third = h.d.acquire(app.space, Request::held()).await;
    assert_eq!(third.refused(), Some(ErrorCode::SpaceAtCapacity));
    // A browser is not shown a starting page for a space that cannot grow.
    let page = h.d.acquire(app.space, Request::page()).await;
    assert_eq!(page.refused(), Some(ErrorCode::SpaceAtCapacity));

    drop(busy);
    h.settle().await;
    let second = waiting.pop().unwrap();
    let first = waiting.pop().unwrap();
    assert!(
        first.is_finished(),
        "the one that waited longest is served first"
    );
    assert!(!second.is_finished());
    drop(first.await.unwrap().lease().unwrap());
    h.settle().await;
    assert!(second.await.unwrap().lease().is_some());
    h.check(app.space);
}

#[tokio::test]
async fn a_caller_that_gives_up_leaves_the_queue_and_frees_nothing_twice() {
    let h = Hub::new();
    let app = App::request().tune(|s| {
        s.capacity.slots_per_instance = Some(1);
        s.capacity.max_instances = Some(1);
    });
    deployed(&h, &app, "h1").await;
    let busy = h.lease(app.space, Request::held()).await;
    let d = h.d.clone();
    let space = app.space;
    let held = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    h.settle().await;
    assert_eq!(h.d.status(app.space).unwrap().waiting, 1);
    // The client disconnects while it waits.
    held.abort();
    let _ = held.await;
    h.settle().await;
    assert_eq!(h.d.status(app.space).unwrap().waiting, 0);
    drop(busy);
    h.settle().await;
    assert_eq!(h.d.status(app.space).unwrap().slots_in_use, 0);
    let lease = h.lease(app.space, Request::held()).await;
    drop(lease);
    h.check(app.space);
}

#[tokio::test]
async fn one_user_holds_no_more_sessions_than_the_limit() {
    let h = Hub::new();
    let app = App::session().tune(|s| {
        s.session.max_sessions_per_user = Some(2);
        s.capacity.slots_per_instance = Some(10);
    });
    deployed(&h, &app, "h1").await;
    let user = UserId::new();
    // The same user in three browsers: three content sessions.
    let request = || {
        Request::page()
            .user(user)
            .content_session(ContentSessionId::new())
    };
    let first = h.lease(app.space, request()).await;
    let _second = h.lease(app.space, request()).await;
    let third = h.d.acquire(app.space, request()).await;
    let Acquired::AtCapacity(refusal) = third else {
        panic!("expected a refusal");
    };
    assert_eq!(refusal.code, ErrorCode::SpaceAtCapacity);
    assert!(refusal.message.contains("max_sessions_per_user"));
    // Other users are not affected, and anonymous visitors are not
    // counted together.
    let other = h.lease(app.space, Browser::new().page()).await;
    drop(other);
    for _ in 0..3 {
        let _ = h.lease(app.space, Request::page()).await;
    }
    // When one of the user's sessions ends, another may begin.
    assert!(h.d.end_session(app.space, first.routing_value().unwrap()));
    let _fourth = h.lease(app.space, request()).await;
    h.check(app.space);
}

#[tokio::test]
async fn the_host_budget_for_instances_stops_growth_with_node_at_capacity() {
    let h = Hub::with(DispatchOptions {
        host_instances: 2,
        ..DispatchOptions::default()
    });
    let greedy = App::request().tune(|s| s.capacity.min_instances = Some(2));
    let modest = App::request().tune(|s| {
        s.capacity.wait_timeout = Some(units::Duration::from_secs(5));
    });
    h.d.set_spec(greedy.space, greedy.spec("g"), Gate::ReadyFirst);
    h.settle().await;
    h.d.set_spec(modest.space, modest.spec("m"), Gate::ReadyFirst);
    h.settle().await;
    assert_eq!(h.d.host_instances(), 2);

    // The modest space is below its own maximum, yet cannot start.
    let page = h.d.acquire(modest.space, Request::page()).await;
    assert_eq!(page.refused(), Some(ErrorCode::NodeAtCapacity));
    let d = h.d.clone();
    let space = modest.space;
    let held = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    h.settle().await;
    assert_eq!(h.starts(), 2, "no instance is started beyond the budget");
    h.run(secs(5)).await;
    assert_eq!(
        held.await.unwrap().refused(),
        Some(ErrorCode::NodeAtCapacity)
    );

    // A change cannot try its new spec either, and says why.
    let change =
        h.d.set_spec(greedy.space, greedy.spec("g2"), Gate::ReadyFirst);
    h.settle().await;
    assert_eq!(
        change.wait().await.unwrap_err().code,
        ErrorCode::NodeAtCapacity
    );
    assert_eq!(h.in_state(greedy.space, InstanceState::Ready).len(), 2);

    // Room appears when the greedy space is removed.
    h.d.remove_space(greedy.space).await;
    h.settle().await;
    assert_eq!(h.d.status(greedy.space), None);
    assert_eq!(h.d.host_instances(), 0);
    let d = h.d.clone();
    let held = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    h.settle().await;
    assert!(held.await.unwrap().lease().is_some());
}

#[tokio::test]
async fn the_host_budget_for_memory_stops_growth_too() {
    let h = Hub::with(DispatchOptions {
        host_memory: Some(units::ByteSize::from_gib(3).as_bytes()),
        ..DispatchOptions::default()
    });
    // Each instance may use 2 GiB, the default: only one fits.
    let app = App::request().tune(|s| s.capacity.min_instances = Some(2));
    h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst);
    h.settle().await;
    h.run(secs(3)).await;
    assert_eq!(h.starts(), 1);
    assert_eq!(h.in_state(app.space, InstanceState::Ready).len(), 1);
}

// ---------------------------------------------------------------------
// Routing values.

#[tokio::test]
async fn a_routing_value_for_a_draining_instance_still_routes_there() {
    let h = Hub::new();
    let app = App::session();
    let old = deployed(&h, &app, "h1").await;
    let browser = Browser::new();
    let (_, routing) = open_session(&h, &app, &browser).await;
    h.d.set_spec(app.space, app.spec("h2"), Gate::ReadyFirst);
    h.settle().await;
    assert_eq!(h.state_of(app.space, &old), Some(InstanceState::Draining));

    let lease = h.lease(app.space, browser.with_cookie(&routing)).await;
    assert_eq!(lease.instance_id(), &old);
    assert_eq!(lease.routing_value(), None);
    // A new session does not go to a draining instance.
    let newcomer = h.lease(app.space, Browser::new().page()).await;
    assert_ne!(newcomer.instance_id(), &old);
    h.check(app.space);
}

#[tokio::test]
async fn a_routing_value_for_an_instance_that_is_gone_is_assigned_anew() {
    let h = Hub::new();
    let app = App::session().tune(|s| {
        s.capacity.drain_timeout = Some(units::Duration::from_mins(1));
    });
    let old = deployed(&h, &app, "h1").await;
    let browser = Browser::new();
    let (_, routing) = open_session(&h, &app, &browser).await;
    let socket = h
        .lease(app.space, browser.with_cookie(&routing).websocket())
        .await;
    h.d.set_spec(app.space, app.spec("h2"), Gate::ReadyFirst);
    h.settle().await;
    h.run(mins(1)).await;
    assert_eq!(h.state_of(app.space, &old), Some(InstanceState::Exited));
    drop(socket);

    let lease = h.lease(app.space, browser.with_cookie(&routing)).await;
    assert_ne!(lease.instance_id(), &old);
    let fresh = lease
        .routing_value()
        .expect("a new session with a new value");
    assert_ne!(fresh, routing);
}

#[tokio::test]
async fn a_forged_stolen_or_foreign_routing_value_is_ignored() {
    let h = Hub::new();
    let app = App::session().tune(|s| s.capacity.min_instances = Some(2));
    let other = App::session();
    h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst);
    h.settle().await;
    deployed(&h, &other, "o1").await;
    let anna = Browser::new();
    let (_, routing) = open_session(&h, &app, &anna).await;
    let sessions = || h.d.status(app.space).unwrap().sessions;
    assert_eq!(sessions(), 1);

    // Tampered with: the payload no longer matches its signature.
    let mut forged = routing.clone().into_bytes();
    forged[10] = if forged[10] == b'0' { b'1' } else { b'0' };
    let forged = String::from_utf8(forged).unwrap();
    // Signed by somebody else.
    let foreign_key = {
        use openseat_types::ports::{SignPurpose, Signer};
        let (payload, _) = routing.split_once('.').unwrap();
        let bytes: Vec<u8> = (0..payload.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&payload[at..at + 2], 16).unwrap())
            .collect();
        common::TestSigner::new(1).sign(SignPurpose::Routing, &bytes)
    };
    let junk = [
        forged,
        foreign_key,
        String::new(),
        "not a routing value".to_owned(),
        "x".repeat(100_000),
    ];
    for (n, value) in junk.iter().enumerate() {
        let lease = h.lease(app.space, anna.with_cookie(value)).await;
        assert!(
            lease.routing_value().is_some(),
            "case {n} begins a new session"
        );
        assert!(h.d.end_session(app.space, lease.routing_value().unwrap()));
        assert!(!h.d.end_session(app.space, value), "case {n} ends nothing");
    }
    assert_eq!(sessions(), 1);

    // Another viewer who got hold of Anna's cookie does not get her
    // session: the value is bound to her content session.
    let thief = Browser::new();
    let stolen = h.lease(app.space, thief.with_cookie(&routing)).await;
    assert!(stolen.routing_value().is_some());
    assert_eq!(sessions(), 2);

    // A value of this space means nothing in another space, and the
    // other way round.
    let elsewhere = h.lease(other.space, anna.with_cookie(&routing)).await;
    let other_value = elsewhere
        .routing_value()
        .expect("a new session there")
        .to_owned();
    assert!(!h.d.end_session(other.space, &routing));
    let back = h.lease(app.space, anna.with_cookie(&other_value)).await;
    assert!(back.routing_value().is_some());
    assert!(!h.d.end_session(SpaceId::new(), &routing));

    // Anna's own value still works after all that.
    let hers = h.lease(app.space, anna.with_cookie(&routing)).await;
    assert_eq!(hers.routing_value(), None);
    h.check(app.space);
    h.check(other.space);
}

// ---------------------------------------------------------------------
// Changing what is running.

#[tokio::test]
async fn a_change_with_nothing_running_starts_nothing() {
    let h = Hub::new();
    let app = App::request();
    h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst)
        .wait()
        .await
        .unwrap();
    h.d.set_spec(app.space, app.spec("h2"), Gate::ReadyFirst)
        .wait()
        .await
        .unwrap();
    h.d.set_spec(app.space, app.spec("h3"), Gate::Force)
        .wait()
        .await
        .unwrap();
    h.settle().await;
    assert_eq!(h.starts(), 0);
    // The next start uses the new spec.
    let d = h.d.clone();
    let space = app.space;
    let held = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    h.settle().await;
    assert!(held.await.unwrap().lease().is_some());
    assert_eq!(h.fake.specs()[0].metadata.spec_hash, "h3");
}

#[tokio::test]
async fn a_forced_change_replaces_instances_at_once() {
    let h = Hub::new();
    let app = App::session().tune(|s| {
        s.capacity.stop_grace = Some(units::Duration::from_secs(3));
    });
    let old = deployed(&h, &app, "leaked").await;
    let browser = Browser::new();
    let (_, routing) = open_session(&h, &app, &browser).await;
    let socket = h
        .lease(app.space, browser.with_cookie(&routing).websocket())
        .await;

    h.fake.push_behaviour(Behaviour::ReadyAfterProbes(1));
    let change = h.d.set_spec(app.space, app.spec("rotated"), Gate::Force);
    h.settle().await;
    // The old instance is stopped without waiting for the new one or for
    // its sessions.
    assert_eq!(h.state_of(app.space, &old), Some(InstanceState::Exited));
    assert_eq!(h.stops(), vec![(old.clone(), secs(3))]);
    assert_eq!(
        h.events.last_cause("instance.stopping").as_deref(),
        Some("forced_change")
    );
    assert_eq!(h.d.status(app.space).unwrap().sessions, 0);
    assert_eq!(h.in_state(app.space, InstanceState::Starting).len(), 1);
    drop(socket);

    h.advance(secs(1)).await;
    change.wait().await.unwrap();
    let ready = h.in_state(app.space, InstanceState::Ready);
    assert_eq!(ready.len(), 1);
    assert_eq!(h.fake.specs()[0].metadata.spec_hash, "rotated");
    let lease = h.lease(app.space, browser.with_cookie(&routing)).await;
    assert_eq!(lease.instance_id(), &ready[0]);
    assert!(lease.routing_value().is_some());
}

#[tokio::test]
async fn a_forced_change_that_does_not_start_is_reported() {
    let h = Hub::new();
    let app = App::request();
    deployed(&h, &app, "h1").await;
    h.fake.push_behaviour(Behaviour::ExitsAtStart { code: 2 });
    let change = h.d.set_spec(app.space, app.spec("h2"), Gate::Force);
    h.settle().await;
    let failure = change.wait().await.unwrap_err();
    assert_eq!(failure.code, ErrorCode::SettingsNewSpecNotReady);
    assert!(failure.message.contains("forced"));
    // The space wants the new spec all the same.
    assert_eq!(
        h.d.status(app.space).unwrap().spec_hash.as_deref(),
        Some("h2")
    );
}

#[tokio::test]
async fn a_change_of_dispatch_settings_alone_applies_at_once_and_restarts_nothing() {
    let h = Hub::new();
    let app = App::request().tune(|s| {
        s.capacity.slots_per_instance = Some(1);
        s.capacity.max_instances = Some(1);
    });
    let instance = deployed(&h, &app, "h1").await;
    let _busy = h.lease(app.space, Request::held()).await;
    let refused = h.d.acquire(app.space, Request::page()).await;
    assert_eq!(refused.refused(), Some(ErrorCode::SpaceAtCapacity));

    let wider = app
        .clone()
        .tune(|s| s.capacity.slots_per_instance = Some(3));
    h.d.set_spec(app.space, wider.spec("h1"), Gate::ReadyFirst)
        .wait()
        .await
        .unwrap();
    h.settle().await;
    assert_eq!(h.starts(), 1);
    assert!(h.stops().is_empty());
    let lease = h.lease(app.space, Request::held()).await;
    assert_eq!(lease.instance_id(), &instance);
    assert_eq!(h.d.status(app.space).unwrap().slots_total, 3);
}

#[tokio::test]
async fn a_newer_change_replaces_one_that_is_under_way() {
    let h = Hub::new();
    let app = App::request();
    let old = deployed(&h, &app, "h1").await;
    h.fake.push_behaviour(Behaviour::NeverReady);
    let slow = h.d.set_spec(app.space, app.spec("h2"), Gate::ReadyFirst);
    h.settle().await;
    let abandoned = h.in_state(app.space, InstanceState::Starting)[0].clone();
    let quick = h.d.set_spec(app.space, app.spec("h3"), Gate::ReadyFirst);
    h.settle().await;
    let failure = slow.wait().await.unwrap_err();
    assert_eq!(failure.code, ErrorCode::DeployCancelled);
    assert_eq!(failure.instance, Some(abandoned.clone()));
    quick.wait().await.unwrap();
    assert_eq!(
        h.state_of(app.space, &abandoned),
        Some(InstanceState::Exited)
    );
    assert_eq!(
        h.d.status(app.space).unwrap().spec_hash.as_deref(),
        Some("h3")
    );
    assert_ne!(h.in_state(app.space, InstanceState::Ready), vec![old]);

    // Asking for the spec the space already runs gives up a pending change.
    h.fake.push_behaviour(Behaviour::NeverReady);
    let pending = h.d.set_spec(app.space, app.spec("h4"), Gate::ReadyFirst);
    h.settle().await;
    h.d.set_spec(app.space, app.spec("h3"), Gate::ReadyFirst)
        .wait()
        .await
        .unwrap();
    assert_eq!(
        pending.wait().await.unwrap_err().code,
        ErrorCode::DeployCancelled
    );
    h.settle().await;
    assert_eq!(h.live(app.space).len(), 1);
}

#[tokio::test]
async fn a_restart_replaces_every_instance_by_the_usual_sequence() {
    let h = Hub::new();
    let app = App::session();
    let old = deployed(&h, &app, "h1").await;
    let browser = Browser::new();
    let (_, routing) = open_session(&h, &app, &browser).await;
    let change = h.d.restart(app.space, Gate::ReadyFirst);
    h.settle().await;
    change.wait().await.unwrap();
    assert_eq!(h.state_of(app.space, &old), Some(InstanceState::Draining));
    let fresh = h.in_state(app.space, InstanceState::Ready);
    assert_eq!(fresh.len(), 1);
    // The session stays where it is until it ends.
    let lease = h.lease(app.space, browser.with_cookie(&routing)).await;
    assert_eq!(lease.instance_id(), &old);
    // A space nobody has deployed has nothing to restart.
    h.d.restart(SpaceId::new(), Gate::Force)
        .wait()
        .await
        .unwrap();
}

// ---------------------------------------------------------------------
// The crash back-off.

fn crash_options() -> DispatchOptions {
    DispatchOptions {
        crash_threshold: 3,
        crash_window: mins(5),
        ..DispatchOptions::default()
    }
}

#[tokio::test]
async fn a_space_that_keeps_crashing_enters_the_back_off_probes_and_leaves_it() {
    let h = Hub::with(crash_options());
    let app = App::request().tune(|s| s.capacity.min_instances = Some(1));
    h.fake.set_behaviour(Behaviour::ExitsAtStart { code: 1 });
    h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst);
    h.settle().await;

    // Three crashes in a row: the scaler stops replacing.
    assert_eq!(h.starts(), 3);
    assert_eq!(h.events.count("instance.crashed"), 3);
    let entered = h.events.of("space.crash_loop");
    assert_eq!(entered.len(), 1);
    assert_eq!(entered[0].reason, Some(ErrorCode::SpaceCrashLoop));
    let status = h.d.status(app.space).unwrap();
    assert_eq!(status.state, SpaceState::CrashLoop);
    assert_eq!(status.next_probe_at, Some(h.clock_wall() + 30_000));

    // Requests get the error, with the time of the next probe.
    let Acquired::AtCapacity(refusal) = h.d.acquire(app.space, Request::page()).await else {
        panic!("expected a refusal");
    };
    assert_eq!(refusal.code, ErrorCode::SpaceCrashLoop);
    assert_eq!(refusal.retry_after, secs(30));
    let held = h.d.acquire(app.space, Request::held()).await;
    assert_eq!(held.refused(), Some(ErrorCode::SpaceCrashLoop));

    // One probe start per interval; the interval doubles after a failure.
    h.run(secs(29)).await;
    assert_eq!(h.starts(), 3);
    h.run(secs(1)).await;
    assert_eq!(h.starts(), 4, "the first probe, after 30 seconds");
    h.run(secs(59)).await;
    assert_eq!(h.starts(), 4);
    h.run(secs(1)).await;
    assert_eq!(h.starts(), 5, "the second probe, 60 seconds later");
    assert_eq!(h.events.count("space.crash_loop"), 3);

    // The application is repaired. The next probe becomes ready and ends
    // the back-off.
    h.fake.set_behaviour(Behaviour::ReadyAfterProbes(0));
    h.run(secs(119)).await;
    assert_eq!(h.d.status(app.space).unwrap().state, SpaceState::CrashLoop);
    h.run(secs(1)).await;
    assert_eq!(h.starts(), 6);
    let status = h.d.status(app.space).unwrap();
    assert_eq!(status.state, SpaceState::Serving);
    assert_eq!(status.next_probe_at, None);
    assert_eq!(h.events.count("space.crash_loop_ended"), 1);
    assert!(
        h.lease(app.space, Request::held())
            .await
            .routing_value()
            .is_none()
    );
}

#[tokio::test]
async fn the_probe_interval_stops_doubling_at_ten_minutes() {
    let h = Hub::with(crash_options());
    let app = App::request().tune(|s| s.capacity.min_instances = Some(1));
    h.fake.set_behaviour(Behaviour::ExitsAtStart { code: 1 });
    h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst);
    h.settle().await;
    // 30 s, 1, 2, 4, 8 minutes, and then every 10 minutes.
    let mut gaps = Vec::new();
    for _ in 0..8 {
        let before = h.starts();
        let mut waited = 0;
        while h.starts() == before {
            h.advance(secs(30)).await;
            waited += 30;
        }
        gaps.push(waited);
    }
    assert_eq!(gaps, vec![30, 60, 120, 240, 480, 600, 600, 600]);
}

#[tokio::test]
async fn a_restart_or_a_new_deployment_ends_the_back_off_at_once() {
    for by_restart in [true, false] {
        let h = Hub::with(crash_options());
        let app = App::request().tune(|s| s.capacity.min_instances = Some(1));
        h.fake.set_behaviour(Behaviour::ExitsAtStart { code: 1 });
        h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst);
        h.settle().await;
        assert_eq!(h.d.status(app.space).unwrap().state, SpaceState::CrashLoop);

        h.fake.set_behaviour(Behaviour::ReadyAfterProbes(0));
        let change = if by_restart {
            h.d.restart(app.space, Gate::ReadyFirst)
        } else {
            h.d.set_spec(app.space, app.spec("h2"), Gate::Deploy)
        };
        h.settle().await;
        change.wait().await.unwrap();
        assert_eq!(h.d.status(app.space).unwrap().state, SpaceState::Serving);
        assert_eq!(h.events.count("space.crash_loop_ended"), 1);
    }
}

#[tokio::test]
async fn crashes_far_apart_do_not_start_a_back_off() {
    let h = Hub::with(crash_options());
    let app = App::request().tune(|s| s.capacity.min_instances = Some(1));
    deployed(&h, &app, "h1").await;
    for _ in 0..5 {
        let ready = h.in_state(app.space, InstanceState::Ready);
        assert!(h.fake.kill(&InstanceRef::new(ready[0].clone()), 1));
        h.run(mins(3)).await;
    }
    assert_eq!(h.events.count("instance.crashed"), 5);
    assert_eq!(h.events.count("space.crash_loop"), 0);
    assert_eq!(h.d.status(app.space).unwrap().state, SpaceState::Serving);
}

#[tokio::test]
async fn an_exit_while_ready_is_a_crash_without_a_reason_code_of_its_own() {
    let h = Hub::new();
    let app = App::request();
    let _ = deployed(&h, &app, "h1").await;
    // The specification has reason codes for an exit at start and for an
    // out-of-memory kill only; the cause is in the event's detail.
    let ready = h.in_state(app.space, InstanceState::Ready);
    h.fake.kill(&InstanceRef::new(ready[0].clone()), 137);
    h.run(secs(1)).await;
    assert_eq!(h.events.last_reason("instance.crashed"), None);
    assert_eq!(
        h.events.last_cause("instance.crashed").as_deref(),
        Some("exited")
    );
}

// ---------------------------------------------------------------------
// Start and stop of the dispatcher itself.

#[tokio::test]
async fn removing_a_space_stops_its_instances_and_refuses_what_waits() {
    let h = Hub::new();
    let app = App::request().tune(|s| {
        s.capacity.slots_per_instance = Some(1);
        s.capacity.max_instances = Some(1);
    });
    let instance = deployed(&h, &app, "h1").await;
    let busy = h.lease(app.space, Request::held()).await;
    let d = h.d.clone();
    let space = app.space;
    let held = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    h.settle().await;
    h.fake.push_behaviour(Behaviour::NeverReady);
    let change = h.d.set_spec(app.space, app.spec("h2"), Gate::ReadyFirst);
    h.settle().await;

    h.d.remove_space(app.space).await;
    assert_eq!(
        held.await.unwrap().refused(),
        Some(ErrorCode::SpaceNotDeployed)
    );
    assert_eq!(
        change.wait().await.unwrap_err().code,
        ErrorCode::SpaceNotDeployed
    );
    assert_eq!(h.fake.instance_count(), 0);
    assert!(h.stops().iter().any(|(id, _)| id == &instance));
    assert_eq!(h.d.status(app.space), None);
    assert_eq!(h.d.host_instances(), 0);
    drop(busy);
    // Removing it again, or a space that never was, is fine.
    h.d.remove_space(app.space).await;
    let gone = h.d.acquire(app.space, Request::held()).await;
    assert_eq!(gone.refused(), Some(ErrorCode::SpaceNotDeployed));
}

#[tokio::test]
async fn shutdown_leaves_instances_running_and_ends_what_is_pending() {
    let h = Hub::new();
    let app = App::request().tune(|s| {
        s.capacity.slots_per_instance = Some(1);
        s.capacity.max_instances = Some(1);
    });
    deployed(&h, &app, "h1").await;
    let busy = h.lease(app.space, Request::held()).await;
    let d = h.d.clone();
    let space = app.space;
    let held = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    h.settle().await;
    h.fake.push_behaviour(Behaviour::NeverReady);
    let change = h.d.set_spec(app.space, app.spec("h2"), Gate::ReadyFirst);
    h.settle().await;
    let running = h.fake.instance_count();
    assert_eq!(running, 2);

    h.d.shutdown();
    h.settle().await;
    assert_eq!(
        held.await.unwrap().refused(),
        Some(ErrorCode::SpaceAtCapacity)
    );
    assert_eq!(
        change.wait().await.unwrap_err().code,
        ErrorCode::DeployInterrupted
    );
    drop(busy);
    h.clock.advance(mins(60));
    h.d.poke_all();
    h.settle().await;
    assert_eq!(h.fake.instance_count(), running, "nothing was stopped");
    assert!(h.stops().is_empty());
    // Nothing new is taken on.
    let late = h.d.set_spec(SpaceId::new(), app.spec("h3"), Gate::Deploy);
    assert_eq!(
        late.wait().await.unwrap_err().code,
        ErrorCode::DeployInterrupted
    );
    let refused = h.d.acquire(app.space, Request::held()).await;
    assert_eq!(refused.refused(), Some(ErrorCode::SpaceAtCapacity));
}

#[tokio::test]
async fn metrics_are_recorded_when_instruments_are_given() {
    use openseat_dispatch::{Dispatcher, FakeClock};
    use openseat_telemetry::{TelemetryConfig, build};
    use std::sync::Arc;
    let (telemetry, _subscriber) = build(&TelemetryConfig::new(None, "test", "0")).unwrap();
    let h = Hub::new();
    let clock = FakeClock::new();
    let d = Dispatcher::new(
        common::set_of(&[(common::DEFAULT, &h.backend)]),
        Arc::new(clock.clone()),
        h.events.clone(),
        Arc::new(common::TestSigner::new(common::SIGNING_KEY)),
        Some(telemetry.metrics().clone()),
        DispatchOptions::default(),
    );
    let h = Hub {
        fake: h.fake.clone(),
        backend: h.backend.clone(),
        clock,
        events: h.events.clone(),
        d,
    };
    // The instruments have no reader here; the scenario shows that
    // recording through them works along the whole life of an instance.
    let app = App::request();
    let instance = deployed(&h, &app, "h1").await;
    let lease = h.lease(app.space, Request::held()).await;
    drop(lease);
    h.fake.kill(&InstanceRef::new(instance), 1);
    h.run(secs(2)).await;
    assert_eq!(h.events.count("instance.crashed"), 1);
}

// ---------------------------------------------------------------------
// Many tasks at once.

/// A small deterministic generator, so that a failure can be repeated.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % sides
    }
}

async fn settle_threads(h: &Hub) {
    let mut quiet = 0;
    for _ in 0..5_000 {
        tokio::time::sleep(Duration::from_millis(1)).await;
        if h.d.is_quiet() {
            quiet += 1;
            if quiet >= 5 {
                return;
            }
        } else {
            quiet = 0;
        }
    }
    panic!("the dispatcher did not settle");
}

fn assert_slots_in_range(h: &Hub, space: SpaceId, slots: u32) {
    h.check(space);
    for instance in h.live(space) {
        assert!(
            instance.slots_in_use <= slots,
            "{} of {slots} slots in use on {}",
            instance.slots_in_use,
            instance.id
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_tasks_acquiring_and_releasing_requests_keep_the_slot_counts_right() {
    let h = std::sync::Arc::new(Hub::new());
    let app = App::request().tune(|s| {
        s.capacity.slots_per_instance = Some(3);
        s.capacity.max_instances = Some(4);
        s.capacity.wait_limit = Some(1_000);
    });
    h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst);
    let space = app.space;
    let mut tasks = Vec::new();
    for seed in 1..=32u64 {
        let h = h.clone();
        tasks.push(tokio::spawn(async move {
            let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let mut granted = 0u32;
            for _ in 0..60 {
                let request = if dice.roll(4) == 0 {
                    Request::page()
                } else {
                    Request::held()
                };
                match h.d.acquire(space, request).await {
                    Acquired::Granted(lease) => {
                        granted += 1;
                        // No lease is ever for an instance that is not ready.
                        assert_eq!(
                            h.state_of(space, lease.instance_id()),
                            Some(InstanceState::Ready)
                        );
                        assert_slots_in_range(&h, space, 3);
                        for _ in 0..dice.roll(4) {
                            tokio::task::yield_now().await;
                        }
                        if dice.roll(2) == 0 {
                            h.d.release(lease);
                        } else {
                            drop(lease);
                        }
                    }
                    Acquired::Wait(_) | Acquired::AtCapacity(_) => {
                        tokio::task::yield_now().await;
                    }
                }
                assert_slots_in_range(&h, space, 3);
            }
            granted
        }));
    }
    let mut granted = 0;
    for task in tasks {
        granted += task.await.expect("no task failed its checks");
    }
    assert!(granted > 500, "most requests were served, got {granted}");
    settle_threads(&h).await;
    let status = h.d.status(space).unwrap();
    assert_eq!((status.slots_in_use, status.waiting), (0, 0));
    assert!(h.starts() <= 4, "never more than `max_instances`");
    assert_slots_in_range(&h, space, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_tasks_opening_and_ending_sessions_keep_the_slot_counts_right() {
    let h = std::sync::Arc::new(Hub::new());
    let app = App::session().tune(|s| {
        s.capacity.slots_per_instance = Some(4);
        s.capacity.max_instances = Some(3);
        s.capacity.wait_limit = Some(1_000);
    });
    h.d.set_spec(app.space, app.spec("h1"), Gate::ReadyFirst);
    let space = app.space;
    let mut tasks = Vec::new();
    for seed in 1..=24u64 {
        let h = h.clone();
        tasks.push(tokio::spawn(async move {
            let mut dice = Dice(seed.wrapping_mul(0x2545_f491_4f6c_dd1d));
            let browser = Browser::new();
            let mut cookie: Option<String> = None;
            let mut sessions = 0u32;
            for _ in 0..80 {
                let mut request = if dice.roll(3) == 0 {
                    Request::held()
                        .user(browser.user)
                        .content_session(browser.content)
                } else {
                    browser.page()
                };
                if let Some(value) = &cookie {
                    request = request.routing(value.clone());
                }
                if dice.roll(5) == 0 {
                    request = request.websocket();
                }
                match h.d.acquire(space, request).await {
                    Acquired::Granted(lease) => {
                        if let Some(value) = lease.routing_value() {
                            sessions += 1;
                            cookie = Some(value.to_owned());
                        }
                        let state = h.state_of(space, lease.instance_id());
                        assert_eq!(state, Some(InstanceState::Ready));
                        assert_slots_in_range(&h, space, 4);
                        tokio::task::yield_now().await;
                        h.d.activity(&lease);
                        drop(lease);
                    }
                    Acquired::Wait(_) | Acquired::AtCapacity(_) => {
                        tokio::task::yield_now().await;
                    }
                }
                if dice.roll(6) == 0
                    && let Some(value) = cookie.take()
                {
                    h.d.end_session(space, &value);
                }
                assert_slots_in_range(&h, space, 4);
            }
            if let Some(value) = cookie {
                h.d.end_session(space, &value);
            }
            sessions
        }));
    }
    let mut sessions = 0;
    for task in tasks {
        sessions += task.await.expect("no task failed its checks");
    }
    assert!(sessions > 50, "sessions were opened, got {sessions}");
    settle_threads(&h).await;
    let status = h.d.status(space).unwrap();
    assert_eq!(
        (status.sessions, status.slots_in_use, status.waiting),
        (0, 0, 0)
    );
    assert!(h.starts() <= 3);
    assert_slots_in_range(&h, space, 4);
}

/// [4.1-B] F2: a restarted Hub that cannot read what a space should run
/// (its version is recorded on no backend yet) holds the space: its
/// instance is left running, untouched and counted, however long it
/// takes. Once the space has a spec, the instance is adopted as usual.
#[tokio::test]
async fn an_instance_of_a_space_whose_spec_cannot_be_read_is_held_not_stopped() {
    let h = Hub::new();
    let app = App::session();
    let instance = deployed(&h, &app, "h1").await;
    h.d.shutdown();
    h.settle().await;
    let stops_before = h.stops().len();

    let h2 = Hub::over(
        h.backend.clone(),
        h.clock.clone(),
        DispatchOptions::default(),
    );
    let report = h2.d.adopt_with(Vec::new(), vec![app.space]).await.unwrap();
    h2.settle().await;
    assert_eq!(report.kept, vec![instance.clone()]);
    assert!(report.stopped.is_empty(), "{:?}", report.stopped);
    assert!(report.draining.is_empty());
    // It is counted against the budget while it is held.
    assert_eq!(h2.d.host_instances(), 1);
    h2.run(mins(30)).await;
    assert_eq!(h2.stops().len(), stops_before, "{:?}", h2.stops());
    assert_eq!(h2.fake.instance_count(), 1);

    // The space's record is assigned: its instance is adopted, not
    // started again.
    let starts = h2.starts();
    let report = h2.d.adopt_spaces(vec![(app.space, app.spec("h1"))]).await;
    h2.settle().await;
    assert_eq!(report.ready, vec![instance.clone()]);
    assert_eq!(h2.starts(), starts);
    let lease = h2.lease(app.space, Browser::new().page()).await;
    assert_eq!(lease.instance_id(), &instance);
    drop(lease);
    assert_eq!(h2.d.host_instances(), 1);
    h2.check(app.space);
}

/// [5.2d3, M-2, M-4] A node that must not run an instance stops it at once
/// with no grace; the instance is on the node's books until the stop is
/// confirmed, so a stop that fails is not taken for an end.
#[tokio::test]
async fn an_instance_stopped_for_a_rejoin_is_on_the_books_until_its_stop_is_confirmed() {
    let h = Hub::new();
    let app = App::request();
    let instance = deployed(&h, &app, "h1").await;
    use std::sync::atomic::Ordering;
    h.backend.stop_fails.store(true, Ordering::SeqCst);
    assert!(h.d.stop_instance_now(app.space, &instance));
    h.run(secs(3)).await;
    assert!(h.d.instance_present(app.space, &instance));
    assert!(
        h.d.live_instances_with_nodes()
            .iter()
            .any(|(space, id, _)| *space == app.space && *id == instance)
    );
    h.backend.stop_fails.store(false, Ordering::SeqCst);
    h.run(secs(5)).await;
    assert!(!h.d.instance_present(app.space, &instance));
    // With no grace, as a crash is stopped.
    let graces: Vec<_> = h
        .fake
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            openseat_exec::fake::Call::Stop { grace, .. } => Some(grace),
            _ => None,
        })
        .collect();
    assert!(!graces.is_empty());
    assert!(graces.iter().all(|g| g.is_zero()), "{graces:?}");
}

/// [5.2d3, M-4] An instance that crashed is on the books, and listed for
/// the comparison with the holder, until its stop is confirmed.
#[tokio::test]
async fn a_crashed_instance_is_listed_until_it_is_retired() {
    let h = Hub::new();
    let app = App::request();
    let instance = deployed(&h, &app, "h1").await;
    use std::sync::atomic::Ordering;
    h.backend.stop_fails.store(true, Ordering::SeqCst);
    let target = openseat_exec::InstanceRef::new(instance.clone());
    assert!(h.fake.kill(&target, 1));
    h.run(secs(10)).await;
    assert_eq!(
        h.state_of(app.space, &instance),
        Some(InstanceState::Crashed)
    );
    assert!(
        h.d.live_instances_with_nodes()
            .iter()
            .any(|(_, id, _)| *id == instance),
        "a crashed instance is not listed"
    );
    h.backend.stop_fails.store(false, Ordering::SeqCst);
    h.run(secs(10)).await;
    assert!(!h.d.instance_present(app.space, &instance));
}
