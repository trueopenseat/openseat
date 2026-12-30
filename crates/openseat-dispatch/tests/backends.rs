//! The dispatcher on a set of backends (stage 4): each space's instances
//! on the backend its version is on, counted against that backend's
//! budget; adoption per backend, with a backend that cannot list held; and
//! the required protections of an instance (C52).

mod common;

use common::{App, Hub, Places, Scripted, secs};
use openseat_dispatch::{
    Acquired, DispatchOptions, FakeClock, Gate, InstanceState, NotSeen, Request,
};
use openseat_exec::InstanceRef;
use openseat_exec::backend::{Capacity, Established, Protection};
use openseat_exec::fake::{Call, FakeBackend};
use openseat_exec::set::{BackendState, Backends, MemoryRecords, Named};
use openseat_types::error::{Error, ErrorCode};
use openseat_types::id::{InstanceId, SpaceId};
use openseat_types::spec::InstanceMetadata;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Two backends, `a` the default and `b`, over records in memory.
struct Two {
    a: Scripted,
    b: Scripted,
    records: Arc<MemoryRecords>,
    required: Vec<Protection>,
}

impl Two {
    fn new() -> Self {
        Self {
            a: Scripted::new(FakeBackend::new()),
            b: Scripted::new(FakeBackend::new()),
            records: Arc::new(MemoryRecords::new()),
            required: Vec::new(),
        }
    }

    fn set(&self) -> Arc<Backends> {
        let named = |name: &str, backend: &Scripted, required: Vec<Protection>| Named {
            name: name.to_owned(),
            required,
            backend: Arc::new(backend.clone()),
        };
        Arc::new(
            Backends::new(
                vec![
                    named("a", &self.a, self.required.clone()),
                    named("b", &self.b, self.required.clone()),
                ],
                "a",
                self.records.clone(),
            )
            .unwrap(),
        )
    }

    /// A Hub process over both backends.
    fn hub(&self, clock: FakeClock, options: DispatchOptions) -> Hub {
        Hub::over_set(self.a.clone(), self.set(), clock, options)
    }
}

/// An application whose instances run on `backend`.
fn app_on(backend: &str) -> (App, impl Fn(&App, &str) -> openseat_dispatch::WantedSpec) {
    let backend = backend.to_owned();
    (App::request(), move |app: &App, hash: &str| {
        let mut spec = app.spec(hash);
        spec.backend.clone_from(&backend);
        spec
    })
}

fn starts(fake: &FakeBackend) -> usize {
    fake.calls()
        .iter()
        .filter(|c| matches!(c, Call::Start { .. }))
        .count()
}

/// An instance a backend holds for a space, as a Hub that stopped left it.
fn existing(fake: &FakeBackend, app: &App, hash: &str) -> InstanceRef {
    let instance = InstanceRef::new(InstanceId::new());
    fake.insert_existing(
        &instance,
        Some(InstanceMetadata {
            instance_id: instance.instance_id.clone(),
            space_id: app.space,
            version_id: app.version,
            spec_hash: hash.to_owned(),
            started_at: 1_700_000_000_000,
            user_id: None,
        }),
    );
    instance
}

#[tokio::test]
async fn each_space_starts_on_the_backend_of_its_version_and_nowhere_else() {
    let two = Two::new();
    let h = two.hub(FakeClock::new(), DispatchOptions::default());
    let (on_a, spec_a) = app_on("a");
    let (on_b, spec_b) = app_on("b");
    for (app, spec) in [(&on_a, spec_a(&on_a, "h")), (&on_b, spec_b(&on_b, "h"))] {
        let change = h.d.set_spec(app.space, spec, Gate::Deploy);
        h.settle().await;
        change.wait().await.unwrap();
    }
    assert_eq!(starts(&two.a.fake), 1);
    assert_eq!(starts(&two.b.fake), 1);
    let on_b_instance = h.in_state(on_b.space, InstanceState::Ready)[0].clone();
    assert!(
        two.b
            .fake
            .specs()
            .iter()
            .any(|s| s.instance_id == on_b_instance)
    );
    // A stop of the instance on `b` reaches `b` alone.
    two.a.fake.clear_calls();
    h.d.remove_space(on_b.space).await;
    h.settle().await;
    assert!(two.a.fake.calls().is_empty(), "{:?}", two.a.fake.calls());
    assert!(
        two.b
            .fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::Stop { instance, .. } if *instance == on_b_instance))
    );
}

/// [4.1-B] With `b` declaring `own` and `max_instances = 1`, a second
/// instance on `b` is refused with `node.at_capacity` while the host
/// budget has room, and instances on `a` still start.
#[tokio::test]
async fn a_backend_of_its_own_capacity_is_counted_against_its_own_limits() {
    let two = Two::new();
    two.b
        .fake
        .update_capabilities(|caps| caps.capacity = Capacity::Own);
    let mut options = DispatchOptions {
        host_instances: 10,
        ..DispatchOptions::default()
    };
    options.budgets = BTreeMap::from([("b".to_owned(), (1, None))]);
    let h = two.hub(FakeClock::new(), options);
    let (mut first, spec_first) = app_on("b");
    first.settings.capacity.min_instances = Some(1);
    let (second, spec_second) = app_on("b");
    let change =
        h.d.set_spec(first.space, spec_first(&first, "1"), Gate::ReadyFirst);
    h.settle().await;
    change.wait().await.unwrap();
    let change =
        h.d.set_spec(second.space, spec_second(&second, "2"), Gate::ReadyFirst);
    h.settle().await;
    change.wait().await.unwrap();
    let refused = h.d.acquire(second.space, Request::page()).await;
    assert_eq!(refused.refused(), Some(ErrorCode::NodeAtCapacity));
    assert_eq!(starts(&two.b.fake), 1, "one instance is `b`'s limit");
    // The host's budget counts none of `b`'s and has room for `a`'s.
    assert_eq!(h.d.host_instances(), 0);
    let (on_a, spec_a) = app_on("a");
    let change =
        h.d.set_spec(on_a.space, spec_a(&on_a, "a"), Gate::ReadyFirst);
    h.settle().await;
    change.wait().await.unwrap();
    let d = h.d.clone();
    let space = on_a.space;
    let held = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    h.settle().await;
    assert!(held.await.unwrap().lease().is_some());
    assert_eq!(starts(&two.a.fake), 1);
    assert_eq!(h.d.host_instances(), 1);
    // Runs count against the budget of their backend too.
    assert!(h.d.reserve_run("b", 0).is_none());
    let run = h.d.reserve_run("a", 0).expect("the host has room");
    assert_eq!(h.d.host_instances(), 2);
    drop(run);
    assert_eq!(h.d.host_instances(), 1);
    // A backend of its own capacity with no limits given has no room.
    let mut none = DispatchOptions::default();
    none.budgets.clear();
    let bare = two.hub(FakeClock::new(), none);
    assert!(bare.d.reserve_run("b", 0).is_none());
}

/// Stage 6, C50 and §2 "Sizes": what a backend adds to every instance
/// (the agent's container of a pod, 64 MiB) is counted in its
/// `max_memory` with the spec's own limit, wherever memory is reserved
/// and released. With room for two instances by their limits alone, the
/// second does not fit once the addition is counted; a backend that adds
/// nothing counts as before.
#[tokio::test]
async fn what_a_backend_adds_to_each_instance_is_counted_in_its_max_memory() {
    const ADDED: u64 = 64 * 1024 * 1024;
    let two = Two::new();
    two.b.fake.update_capabilities(|caps| {
        caps.capacity = Capacity::Own;
        caps.instance_memory = ADDED;
    });
    let (mut first, spec_first) = app_on("b");
    first.settings.capacity.min_instances = Some(1);
    let (second, spec_second) = app_on("b");
    let own = spec_first(&first, "1").settings.memory.as_bytes();
    assert_eq!(own, spec_second(&second, "2").settings.memory.as_bytes());
    assert!(own > 0);
    // Two instances by their limits, and the agent's memory of one: not
    // of two.
    let max_memory = 2 * own + ADDED;
    let mut options = DispatchOptions {
        host_instances: 10,
        ..DispatchOptions::default()
    };
    options.budgets = BTreeMap::from([("b".to_owned(), (10, Some(max_memory)))]);
    let h = two.hub(FakeClock::new(), options);
    let change =
        h.d.set_spec(first.space, spec_first(&first, "1"), Gate::ReadyFirst);
    h.settle().await;
    change.wait().await.unwrap();
    let change =
        h.d.set_spec(second.space, spec_second(&second, "2"), Gate::ReadyFirst);
    h.settle().await;
    change.wait().await.unwrap();
    let refused = h.d.acquire(second.space, Request::page()).await;
    assert_eq!(refused.refused(), Some(ErrorCode::NodeAtCapacity));
    assert_eq!(starts(&two.b.fake), 1, "the second would pass `max_memory`");
    // Runs are pods with an agent too: what is left is `own`, which a run
    // of that limit does not fit into, and one smaller by the addition
    // does. Its release gives back what its reservation took.
    assert!(h.d.reserve_run("b", own).is_none());
    let run = h.d.reserve_run("b", own - ADDED).expect("it fits exactly");
    assert!(h.d.reserve_run("b", 0).is_none(), "nothing is left");
    drop(run);
    let again = h.d.reserve_run("b", own - ADDED).expect("the room is back");
    drop(again);
    // The first instance's end gives back its limit and the addition:
    // then the second starts.
    h.d.remove_space(first.space).await;
    h.settle().await;
    let d = h.d.clone();
    let space = second.space;
    let held = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    h.settle().await;
    assert!(held.await.unwrap().lease().is_some());
    assert_eq!(starts(&two.b.fake), 2);
    // A backend that adds nothing counts the limits alone: the same two
    // instances fit the same memory.
    let plain = Two::new();
    plain
        .b
        .fake
        .update_capabilities(|caps| caps.capacity = Capacity::Own);
    let mut options = DispatchOptions {
        host_instances: 10,
        ..DispatchOptions::default()
    };
    options.budgets = BTreeMap::from([("b".to_owned(), (10, Some(max_memory)))]);
    let h = plain.hub(FakeClock::new(), options);
    let run = h.d.reserve_run("b", own).expect("one");
    let other = h.d.reserve_run("b", own).expect("two");
    assert!(h.d.reserve_run("b", ADDED + 1).is_none());
    drop((run, other));
}

/// [4.1-B] An instance of a space on `a` that `b` lists after a restart is
/// drained and stopped; one that `a` lists with the right spec hash is
/// adopted; with `b` stopped, an instance `b` lists is stopped (C40, C59).
#[tokio::test]
async fn adoption_drains_what_another_backend_lists_and_stops_what_a_stopped_one_lists() {
    let two = Two::new();
    let (app, spec) = app_on("a");
    let right = existing(&two.a.fake, &app, "h1");
    let left_behind = existing(&two.b.fake, &app, "h1");
    let clock = FakeClock::new();
    let h = two.hub(clock.clone(), DispatchOptions::default());
    let report =
        h.d.adopt(vec![(app.space, spec(&app, "h1"))])
            .await
            .unwrap();
    h.settle().await;
    assert_eq!(report.ready, vec![right.instance_id.clone()]);
    assert_eq!(report.draining, vec![left_behind.instance_id.clone()]);
    assert!(report.held.is_empty());
    // It drains, and is stopped on `b`, where it runs.
    h.run(secs(20 * 60)).await;
    assert!(
        two.b.fake.calls().iter().any(
            |c| matches!(c, Call::Stop { instance, .. } if *instance == left_behind.instance_id)
        )
    );
    // `a` stops only its own instance, once the space has been idle.
    assert!(
        two.a
            .fake
            .calls()
            .iter()
            .all(|c| !matches!(c, Call::Stop { instance, .. } if *instance != right.instance_id)),
        "{:?}",
        two.a.fake.calls()
    );
    assert_eq!(starts(&two.a.fake) + starts(&two.b.fake), 0);

    // With `b` stopped, what it lists is stopped at once.
    let (other, other_spec) = app_on("b");
    let on_stopped = existing(&two.b.fake, &other, "h2");
    two.records.set_state("b", BackendState::Stopped);
    let h2 = two.hub(clock, DispatchOptions::default());
    let report =
        h2.d.adopt(vec![
            (app.space, spec(&app, "h1")),
            (other.space, other_spec(&other, "h2")),
        ])
        .await
        .unwrap();
    assert!(
        report
            .stopped
            .contains(&(on_stopped.instance_id.clone(), "backend_stopped"))
    );
    assert!(
        two.b.fake.calls().iter().any(
            |c| matches!(c, Call::Stop { instance, .. } if *instance == on_stopped.instance_id)
        )
    );
}

/// A backend that cannot list holds its spaces: nothing starts for them
/// and nothing of theirs is taken as gone, while the other backend's
/// instances are adopted and served. When it lists again its instances
/// are adopted, not started a second time.
#[tokio::test]
async fn a_backend_that_cannot_list_holds_its_spaces_until_it_lists_again() {
    let two = Two::new();
    let (on_a, spec_a) = app_on("a");
    let (on_b, spec_b) = app_on("b");
    let mut on_b = on_b;
    on_b.settings.capacity.min_instances = Some(1);
    let on_a_instance = existing(&two.a.fake, &on_a, "a1");
    let on_b_instance = existing(&two.b.fake, &on_b, "b1");
    two.b
        .fake
        .fail_list(Some(Error::new(ErrorCode::StorageNoSpace, "cannot list")));
    let h = two.hub(FakeClock::new(), DispatchOptions::default());
    let report =
        h.d.adopt(vec![
            (on_a.space, spec_a(&on_a, "a1")),
            (on_b.space, spec_b(&on_b, "b1")),
        ])
        .await
        .unwrap();
    h.settle().await;
    assert_eq!(report.ready, vec![on_a_instance.instance_id.clone()]);
    assert_eq!(report.held.len(), 1);
    assert_eq!(report.held[0].0, "b");
    assert_eq!(h.d.held_backends(), vec!["b".to_owned()]);
    // `a`'s space serves; `b`'s starts nothing and stops nothing.
    assert!(
        h.d.acquire(on_a.space, Request::page())
            .await
            .lease()
            .is_some()
    );
    h.run(secs(30)).await;
    assert_eq!(starts(&two.b.fake), 0, "no second copy beside the held one");
    assert!(
        !two.b
            .fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::Stop { .. }))
    );
    assert_eq!(
        h.d.acquire(on_b.space, Request::page()).await.refused(),
        Some(ErrorCode::NodeAtCapacity)
    );
    // The answer says why: the backend has not listed, the host is not
    // full.
    match h.d.acquire(on_b.space, Request::page()).await {
        Acquired::AtCapacity(refusal) => assert!(
            refusal
                .message
                .contains("`b` could not list its instances yet"),
            "{}",
            refusal.message
        ),
        other => panic!("{other:?}"),
    }

    // Still failing: still held.
    let again = h.d.adopt_held().await;
    assert_eq!(again.held.len(), 1);
    // It lists again: its instance is adopted and serves.
    two.b.fake.fail_list(None);
    let report = h.d.adopt_held().await;
    h.settle().await;
    assert!(report.held.is_empty(), "{report:?}");
    assert_eq!(report.ready, vec![on_b_instance.instance_id.clone()]);
    assert!(h.d.held_backends().is_empty());
    assert!(
        h.d.acquire(on_b.space, Request::page())
            .await
            .lease()
            .is_some()
    );
    h.settle().await;
    assert_eq!(starts(&two.b.fake), 0, "adopted, not started twice");
    assert_eq!(starts(&two.a.fake), 0);
}

/// [4.1-B] A `systemd`-like fake whose protections are `Pending`, with the
/// default `require`: a space scaled to zero starts again on a request
/// (C52). One established `Missing` refuses the start before the backend
/// is reached: the change fails with the protection's own code, and no
/// room of the budget stays taken (F4).
#[tokio::test]
async fn a_pending_protection_does_not_keep_a_space_from_starting_again() {
    let mut two = Two::new();
    two.required = Protection::ALL.to_vec();
    for protection in Protection::ALL {
        let pending = Established::pending("not yet probed");
        two.a
            .fake
            .set_protection(protection, pending.clone(), pending.clone());
        two.b.fake.set_protection(
            protection,
            Established::missing("the probe saw it allowed"),
            pending,
        );
    }
    let h = two.hub(FakeClock::new(), DispatchOptions::default());
    let (app, spec) = app_on("a");
    let change = h.d.set_spec(app.space, spec(&app, "z"), Gate::ReadyFirst);
    h.settle().await;
    change.wait().await.unwrap();
    assert_eq!(starts(&two.a.fake), 0, "scaled to zero");
    let d = h.d.clone();
    let space = app.space;
    let held = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    h.settle().await;
    assert!(held.await.unwrap().lease().is_some());
    assert_eq!(starts(&two.a.fake), 1, "started again on a request");

    let (refused, refused_spec) = app_on("b");
    let change =
        h.d.set_spec(refused.space, refused_spec(&refused, "z"), Gate::Deploy);
    h.settle().await;
    let error = change.wait().await.unwrap_err();
    assert_eq!(
        error.code,
        ErrorCode::IsolationProtectionMissing,
        "{error:?}"
    );
    assert_eq!(
        error.reason,
        Some(ErrorCode::IsolationProtectionMissing),
        "{error:?}"
    );
    assert!(error.message.contains("`b`"), "{}", error.message);
    assert_eq!(starts(&two.b.fake), 0);
    h.settle().await;
    assert_eq!(h.d.host_instances(), 1, "only the instance on `a`");
    assert!(h.live(refused.space).is_empty());
    assert!(h.events.of("space.crash_loop").is_empty());
}

/// Asks for a slot of `space` as a request that waits, and answers what
/// the dispatcher gave: `Ok` with a lease, or the refusal's code.
async fn ask(h: &Hub, space: openseat_types::id::SpaceId) -> Result<(), ErrorCode> {
    let d = h.d.clone();
    let asked = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    h.settle().await;
    let acquired = asked.await.unwrap();
    match acquired.refused() {
        Some(code) => Err(code),
        None => {
            assert!(acquired.lease().is_some());
            Ok(())
        }
    }
}

/// [4.1-B] F1: a space on a stopped backend, scaled to zero, asked for
/// again and again over two hours. Each start is refused by the set before
/// the backend is reached: requests get `backend.stopped`, no room of the
/// host's budget stays taken, nothing is stopped or retried, and the space
/// does not back off as if it crashed. A space on `a` still starts, and
/// `b`'s space starts once `b` is open again.
#[tokio::test]
async fn starts_the_set_refuses_cost_nothing_and_keep_their_code() {
    let two = Two::new();
    let options = DispatchOptions {
        host_instances: 3,
        ..DispatchOptions::default()
    };
    let h = two.hub(FakeClock::new(), options);
    let (on_b, spec_b) = app_on("b");
    let change =
        h.d.set_spec(on_b.space, spec_b(&on_b, "z"), Gate::ReadyFirst);
    h.settle().await;
    change.wait().await.unwrap();
    two.records.set_state("b", BackendState::Stopped);
    for _ in 0..12 {
        assert_eq!(ask(&h, on_b.space).await, Err(ErrorCode::BackendStopped));
        h.run(secs(10 * 60)).await;
        assert_eq!(h.d.host_instances(), 0);
    }
    assert!(two.b.fake.calls().is_empty(), "{:?}", two.b.fake.calls());
    assert!(h.live(on_b.space).is_empty());
    assert!(h.events.of("space.crash_loop").is_empty());
    assert!(h.events.of("instance.crashed").is_empty());

    let (on_a, spec_a) = app_on("a");
    let change =
        h.d.set_spec(on_a.space, spec_a(&on_a, "a"), Gate::ReadyFirst);
    h.settle().await;
    change.wait().await.unwrap();
    assert_eq!(ask(&h, on_a.space).await, Ok(()));
    assert_eq!(h.d.host_instances(), 1);

    two.records.set_state("b", BackendState::Open);
    h.run(secs(10)).await;
    assert_eq!(ask(&h, on_b.space).await, Ok(()));
    assert_eq!(starts(&two.b.fake), 1);
}

/// An environment that is not on disk refuses the start before the backend
/// is reached: requests get the code of it, the space does not back off as
/// if it crashed, and a space that keeps a minimum of instances looks again
/// at most every half minute. A place that does not answer is not said to be
/// missing. Once the environment is seen again, the space is served.
#[tokio::test]
async fn a_missing_environment_is_no_crash_and_is_found_again() {
    let two = Two::new();
    let h = two.hub(FakeClock::new(), DispatchOptions::default());
    let (app, spec) = app_on("b");
    let change = h.d.set_spec(app.space, spec(&app, "z"), Gate::ReadyFirst);
    h.settle().await;
    change.wait().await.unwrap();
    for (look, code) in [
        (Ok(true), ErrorCode::BackendEnvironmentMissing),
        (
            Err(std::io::ErrorKind::TimedOut),
            ErrorCode::BackendRuntimeUnavailable,
        ),
    ] {
        two.b.fake.set_environment_look(look);
        for _ in 0..12 {
            assert_eq!(ask(&h, app.space).await, Err(code));
            h.run(secs(10 * 60)).await;
            assert_eq!(h.d.host_instances(), 0);
        }
    }
    assert!(two.b.fake.calls().is_empty(), "{:?}", two.b.fake.calls());
    assert!(h.live(app.space).is_empty());
    assert!(h.events.of("space.crash_loop").is_empty());
    assert!(h.events.of("instance.crashed").is_empty());
    two.b.fake.set_environment_look(Ok(false));
    h.run(secs(30)).await;
    assert_eq!(ask(&h, app.space).await, Ok(()));
    assert_eq!(starts(&two.b.fake), 1);

    // One instance is always wanted: the tries go on, further apart.
    let (warm, spec) = app_on("b");
    let mut wanted = spec(&warm, "w");
    wanted.settings.min_instances = 1;
    two.b.fake.set_environment_look(Ok(true));
    let _ = h.d.set_spec(warm.space, wanted, Gate::ReadyFirst);
    h.run(secs(60 * 60)).await;
    let tries = h
        .events
        .of("instance.start_failed")
        .iter()
        .filter(|event| event.space_id == Some(warm.space))
        .count();
    assert!((60..=125).contains(&tries), "{tries} tries in an hour");
    assert_eq!(starts(&two.b.fake), 1);
    two.b.fake.set_environment_look(Ok(false));
    h.run(secs(40)).await;
    assert_eq!(starts(&two.b.fake), 2);
}

/// [4.1-B] C59: `b` is stopped after a deployment began and just before
/// its new instance starts. The change fails with `backend.stopped`, not as
/// a crash at start, and what ran before still serves.
#[tokio::test]
async fn a_change_whose_instance_is_refused_fails_with_the_backend_s_code() {
    let two = Two::new();
    let h = two.hub(FakeClock::new(), DispatchOptions::default());
    let (on_b, spec_b) = app_on("b");
    let change = h.d.set_spec(on_b.space, spec_b(&on_b, "1"), Gate::Deploy);
    h.settle().await;
    change.wait().await.unwrap();
    let serving = h.in_state(on_b.space, InstanceState::Ready);
    assert_eq!(serving.len(), 1);
    // The change is begun; the stop lands before its instance starts.
    let change = h.d.set_spec(on_b.space, spec_b(&on_b, "2"), Gate::Deploy);
    two.records.set_state("b", BackendState::Stopped);
    h.settle().await;
    let error = change.wait().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::BackendStopped, "{error:?}");
    assert_eq!(error.reason, Some(ErrorCode::BackendStopped));
    assert!(error.message.contains("`b`"), "{}", error.message);
    assert_eq!(h.in_state(on_b.space, InstanceState::Ready), serving);
    assert_eq!(starts(&two.b.fake), 1);
    assert!(h.events.of("instance.crashed").is_empty());
    assert!(h.events.of("space.crash_loop").is_empty());
}

/// [4.1-E] While a move holds a space, its instances drain and a request
/// starts no instance of it on either backend; it waits. A change to
/// another version fails. Only the version the hold allows, the move's own
/// deployment's, starts, and the waiting request is served by it.
#[tokio::test]
async fn a_held_space_starts_only_the_instances_of_the_moves_own_version() {
    let two = Two::new();
    let h = two.hub(FakeClock::new(), DispatchOptions::default());
    let (app, spec_a) = app_on("a");
    let change = h.d.set_spec(app.space, spec_a(&app, "h"), Gate::Deploy);
    h.settle().await;
    change.wait().await.unwrap();
    let old = h.in_state(app.space, InstanceState::Ready);
    assert_eq!(old.len(), 1);

    let hold = h.d.hold(app.space);
    assert_eq!(hold.space(), app.space);
    h.settle().await;
    tokio::time::timeout(std::time::Duration::from_secs(10), hold.drained())
        .await
        .expect("the old instance drains");
    assert_eq!(hold.others_left(), 0);
    assert!(
        two.a
            .fake
            .calls()
            .iter()
            .any(|c| matches!(c, Call::Stop { instance, .. } if *instance == old[0]))
    );
    let (starts_a, starts_b) = (starts(&two.a.fake), starts(&two.b.fake));

    // A request waits, and starts nothing anywhere.
    let d = h.d.clone();
    let space = app.space;
    let asked = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    h.settle().await;
    h.advance(secs(1)).await;
    assert!(!asked.is_finished(), "the request waits");
    assert_eq!(starts(&two.a.fake), starts_a);
    assert_eq!(starts(&two.b.fake), starts_b);

    // A change to a version the hold does not allow fails.
    let mut other = spec_a(&app, "other");
    other.version_id = openseat_types::id::VersionId::new();
    let refused = h.d.set_spec(app.space, other, Gate::Deploy);
    h.settle().await;
    assert_eq!(
        refused.wait().await.unwrap_err().code,
        ErrorCode::DeployInProgress
    );
    assert_eq!(starts(&two.a.fake), starts_a);

    // The move's own version on `b` starts, and serves the request.
    let mut moved = spec_a(&app, "moved");
    moved.backend = "b".to_owned();
    moved.version_id = openseat_types::id::VersionId::new();
    hold.allow(moved.version_id);
    let change = h.d.set_spec(app.space, moved.clone(), Gate::Deploy);
    h.settle().await;
    change.wait().await.unwrap();
    assert_eq!(starts(&two.b.fake), starts_b + 1);
    assert_eq!(starts(&two.a.fake), starts_a);
    let lease = asked.await.unwrap().lease().expect("the request is served");
    assert_eq!(lease.version_id(), moved.version_id);
    drop(lease);
    drop(hold);
    h.settle().await;
    assert!(h.d.status(app.space).is_some());
}

/// [4.1-E] A hold of a space the dispatcher does not know yet, such as one
/// left out at a Hub's start, still keeps its instances from starting
/// until it is dropped.
#[tokio::test]
async fn a_hold_taken_before_the_space_is_known_keeps_it_from_starting() {
    let two = Two::new();
    let h = two.hub(FakeClock::new(), DispatchOptions::default());
    let (app, spec_a) = app_on("a");
    let hold = h.d.hold(app.space);
    let change = h.d.set_spec(app.space, spec_a(&app, "h"), Gate::ReadyFirst);
    h.settle().await;
    let d = h.d.clone();
    let space = app.space;
    let asked = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    h.settle().await;
    h.advance(secs(1)).await;
    assert!(!asked.is_finished(), "the request waits");
    assert_eq!(starts(&two.a.fake), 0);
    drop(hold);
    h.settle().await;
    // The spec is either kept and starts now, or was refused while held
    // and is set again, as a resync does.
    if tokio::time::timeout(std::time::Duration::from_secs(10), change.wait())
        .await
        .expect("the change ends")
        .is_err()
    {
        let again = h.d.set_spec(app.space, spec_a(&app, "h"), Gate::ReadyFirst);
        h.settle().await;
        again.wait().await.unwrap();
    }
    h.settle().await;
    let served = tokio::time::timeout(std::time::Duration::from_secs(10), asked)
        .await
        .expect("the request is answered")
        .unwrap();
    assert!(
        served.lease().is_some(),
        "the request is served once the hold is gone"
    );
    assert_eq!(starts(&two.a.fake), 1);
}

/// [6.1-D3] C37: a pod of a backend that is not an instance (a build's
/// pod, a maintenance pod of the `kubernetes` kind) takes room as an
/// instance does, in `max_instances` and in `max_memory`: with it, an
/// instance that would pass a limit is not started; its end gives the
/// room back. A pod that is already there is counted whatever the limits
/// say.
#[tokio::test]
async fn a_pod_that_is_no_instance_counts_in_its_backends_limits() {
    use openseat_exec::kubernetes::tasks::PodRoom;
    const POD: u64 = 256 * 1024 * 1024;
    let two = Two::new();
    two.b
        .fake
        .update_capabilities(|caps| caps.capacity = Capacity::Own);
    let (app, spec) = app_on("b");
    let own = spec(&app, "1").settings.memory.as_bytes();
    let mut options = DispatchOptions {
        host_instances: 10,
        ..DispatchOptions::default()
    };
    // Memory for the pod and one instance; two places.
    options.budgets = BTreeMap::from([("b".to_owned(), (2, Some(POD + own)))]);
    let h = two.hub(FakeClock::new(), options);
    let room: &dyn PodRoom = &h.d;
    // By memory: one pod fits, a second does not.
    let pod = room.take("b", POD).expect("the pod fits");
    assert!(room.take("b", own + 1).is_none(), "past `max_memory`");
    // By number: the pod and one more are the backend's two.
    let small = room.take("b", 1).expect("a second place");
    assert!(room.take("b", 0).is_none(), "past `max_instances`");
    // With both places taken no instance starts.
    let change = h.d.set_spec(app.space, spec(&app, "1"), Gate::ReadyFirst);
    h.settle().await;
    change.wait().await.unwrap();
    let refused = h.d.acquire(app.space, Request::page()).await;
    assert_eq!(refused.refused(), Some(ErrorCode::NodeAtCapacity));
    assert_eq!(starts(&two.b.fake), 0);
    // A pod found after a restart is counted without being asked for.
    let found = room.count("b", POD);
    drop(small);
    assert!(room.take("b", 0).is_none(), "the counted pod has the place");
    drop(found);
    // The place is back: the instance starts beside the build's pod.
    let d = h.d.clone();
    let space = app.space;
    let held = tokio::spawn(async move { d.acquire(space, Request::held()).await });
    h.settle().await;
    assert!(held.await.unwrap().lease().is_some());
    assert_eq!(starts(&two.b.fake), 1);
    drop(pod);
}

/// While a backend has not listed its instances, or instances of a space
/// wait for its spec, this node does not know what it runs: the comparison
/// takes no place off.
#[tokio::test]
async fn no_place_is_taken_off_while_instances_are_held() {
    let two = Two::new();
    let (app, spec) = app_on("b");
    existing(&two.b.fake, &app, "h");
    two.b
        .fake
        .fail_list(Some(Error::new(ErrorCode::StorageNoSpace, "cannot list")));
    let h = two.hub(FakeClock::new(), DispatchOptions::default());
    let places = Places::default();
    let node = h.join(&places, None);
    let limits = openseat_types::ports::PlaceLimits {
        min: 0,
        max: 5,
        one: false,
    };
    use openseat_types::ports::Placement;
    node.claim(
        app.space,
        app.version,
        0,
        limits,
        openseat_types::ports::ClaimReason::Demand,
        None,
    )
    .await
    .unwrap();
    // While the first look at the backends goes on.
    two.a.list_held.store(true, Ordering::SeqCst);
    let d = h.d.clone();
    let held = vec![app.space];
    let adopting = tokio::spawn(async move { d.adopt_with(Vec::new(), held).await });
    let seen = async {
        while !h.d.may_run_unseen(app.space) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), seen)
        .await
        .expect("the adoption is not seen");
    h.d.compare_places().await.unwrap();
    assert_eq!(places.of(&node.id, app.space), 1, "the look goes on");
    two.a.list_held.store(false, Ordering::SeqCst);
    adopting.await.unwrap().unwrap();
    assert!(h.d.may_run_unseen(app.space));
    h.d.compare_places().await.unwrap();
    assert_eq!(places.of(&node.id, app.space), 1, "the backend is held");
    // It lists: the space has no spec yet.
    two.b.fake.fail_list(None);
    h.d.adopt_held().await;
    assert!(h.d.held_backends().is_empty());
    assert!(h.d.may_run_unseen(app.space));
    assert!(!h.d.may_run_unseen(SpaceId::new()));
    h.d.compare_places().await.unwrap();
    assert_eq!(places.of(&node.id, app.space), 1, "the space is held");
    // Now everything is known, and the instance is of an earlier spec.
    h.d.adopt_spaces(vec![(app.space, spec(&app, "next"))])
        .await;
    assert!(!h.d.may_run_unseen(app.space));
    h.d.compare_places().await.unwrap();
    assert_eq!(places.of(&node.id, app.space), 0);
}

/// [C75, C95] A held backend lists again: with
/// [`Dispatcher::adopt_held_paused`] no place is claimed for what was
/// adopted until the caller has stopped what the node may not keep. While
/// the backend does not answer nothing is paused.
#[tokio::test]
async fn what_a_held_backend_lists_later_gets_no_place_until_the_caller_says() {
    let two = Two::new();
    let (app, spec) = app_on("b");
    let instance = existing(&two.b.fake, &app, "h");
    two.b
        .fake
        .fail_list(Some(Error::new(ErrorCode::StorageNoSpace, "cannot list")));
    let h = two.hub(FakeClock::new(), DispatchOptions::default());
    let places = Places::default();
    let node = h.join(&places, None);
    h.d.adopt(vec![(app.space, spec(&app, "h"))]).await.unwrap();
    let (report, paused) = h.d.adopt_held_paused().await;
    assert_eq!(report.held.len(), 1);
    assert!(paused.is_none());
    two.b.fake.fail_list(None);
    let (report, paused) = h.d.adopt_held_paused().await;
    assert_eq!(report.ready, vec![instance.instance_id.clone()]);
    assert!(paused.is_some());
    assert_eq!(h.d.compare_places().await.unwrap().claimed, Vec::new());
    assert_eq!(places.of(&node.id, app.space), 0);
    drop(paused);
    assert_eq!(
        h.d.compare_places().await.unwrap().claimed,
        vec![instance.instance_id]
    );
    assert_eq!(places.of(&node.id, app.space), 1);
}

/// A space of which nothing is known keeps its places, and no other one does
/// for it: an old entry there still goes.
#[tokio::test]
async fn only_the_places_of_what_is_held_are_kept() {
    let two = Two::new();
    let (app, spec) = app_on("b");
    let (other, _) = app_on("a");
    existing(&two.b.fake, &app, "h");
    two.b
        .fake
        .fail_list(Some(Error::new(ErrorCode::StorageNoSpace, "cannot list")));
    let h = two.hub(FakeClock::new(), DispatchOptions::default());
    let places = Places::default();
    let node = h.join(&places, None);
    places.is_on(app.space, "b");
    places.is_on(other.space, "a");
    let claims = async || {
        let limits = openseat_types::ports::PlaceLimits {
            min: 0,
            max: 5,
            one: false,
        };
        use openseat_types::ports::{ClaimReason, Placement};
        for app in [&app, &other] {
            if places.of(&node.id, app.space) == 0 {
                node.claim(app.space, app.version, 0, limits, ClaimReason::Demand, None)
                    .await
                    .unwrap();
            }
        }
    };
    claims().await;
    // The backend `b` does not answer, for days.
    h.d.adopt_with(Vec::new(), vec![app.space]).await.unwrap();
    assert!(h.d.runs_unseen());
    h.d.compare_places().await.unwrap();
    assert_eq!(places.of(&node.id, app.space), 1, "the backend is held");
    assert_eq!(places.of(&node.id, other.space), 0);
    // It answers, and the space has no spec.
    claims().await;
    two.b.fake.fail_list(None);
    h.d.adopt_held().await;
    h.d.compare_places().await.unwrap();
    assert_eq!(places.of(&node.id, app.space), 1, "the space is held");
    assert_eq!(places.of(&node.id, other.space), 0);
    assert!(h.d.runs_unseen());
    let named = NotSeen {
        spaces: vec![app.space],
        ..NotSeen::default()
    };
    assert_eq!(h.d.not_seen(), named);
    // It runs and drains without a place.
    h.d.adopt_spaces(vec![(app.space, spec(&app, "next"))])
        .await;
    h.d.compare_places().await.unwrap();
    assert_eq!(places.of(&node.id, app.space), 0);
    assert_eq!(h.d.not_seen(), NotSeen::default(), "it is counted");
    // That is what no place shows, until it is over.
    assert!(!h.d.may_run_unseen(app.space));
    assert!(h.d.runs_unseen());
    let instance = h.d.status(app.space).unwrap().instances[0].id.clone();
    h.d.stop_instance(app.space, &instance).unwrap();
    for _ in 0..200 {
        if !h.d.runs_unseen() {
            break;
        }
        h.clock.advance(Duration::from_millis(500));
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(!h.d.runs_unseen());
}

async fn a_place(node: &common::NodePlaces, app: &App) {
    use openseat_types::ports::{ClaimReason, PlaceLimits, Placement};
    let limits = PlaceLimits {
        min: 0,
        max: 5,
        one: false,
    };
    node.claim(app.space, app.version, 0, limits, ClaimReason::Demand, None)
        .await
        .unwrap();
}

/// A space that this node wants on a backend that does not answer keeps its
/// places, also where the store still has it on another one.
#[tokio::test]
async fn a_space_wanted_on_a_held_backend_keeps_its_places() {
    let two = Two::new();
    let (app, spec) = app_on("b");
    existing(&two.b.fake, &app, "h");
    two.b
        .fake
        .fail_list(Some(Error::new(ErrorCode::StorageNoSpace, "cannot list")));
    let h = two.hub(FakeClock::new(), DispatchOptions::default());
    let places = Places::default();
    let node = h.join(&places, None);
    places.is_on(app.space, "a");
    a_place(&node, &app).await;
    h.d.adopt(vec![(app.space, spec(&app, "h"))]).await.unwrap();
    h.d.compare_places().await.unwrap();
    assert_eq!(places.of(&node.id, app.space), 1);
}

/// The clock of a dispatcher that is asked, each time it reads the hour,
/// whether the space may run something unseen.
struct Asks {
    clock: FakeClock,
    space: SpaceId,
    of: std::sync::OnceLock<openseat_dispatch::Dispatcher>,
    said: std::sync::Mutex<Vec<bool>>,
}

impl openseat_dispatch::Clock for Asks {
    fn now(&self) -> u64 {
        self.clock.now()
    }

    fn wall_ms(&self) -> i64 {
        if let Some(of) = self.of.get() {
            self.said
                .lock()
                .unwrap()
                .push(of.may_run_unseen(self.space));
        }
        self.clock.wall_ms()
    }

    fn sleep(&self, duration: Duration) -> openseat_dispatch::clock::Sleep {
        self.clock.sleep(duration)
    }
}

/// While the instances of a held space get their spec, they are neither held
/// nor counted yet: the space may run something unseen.
#[tokio::test]
async fn a_held_space_is_not_taken_for_empty_while_it_is_placed() {
    let two = Two::new();
    let (app, spec) = app_on("b");
    existing(&two.b.fake, &app, "h");
    let clock = Arc::new(Asks {
        clock: FakeClock::new(),
        space: app.space,
        of: std::sync::OnceLock::new(),
        said: std::sync::Mutex::default(),
    });
    let d = openseat_dispatch::Dispatcher::new(
        two.set(),
        clock.clone(),
        Arc::new(common::EventLog::default()),
        Arc::new(common::TestSigner::new(common::SIGNING_KEY)),
        None,
        DispatchOptions::default(),
    );
    d.adopt_with(Vec::new(), vec![app.space]).await.unwrap();
    assert!(d.may_run_unseen(app.space));
    assert!(clock.of.set(d.clone()).is_ok());
    drop(d.set_spec(app.space, spec(&app, "next"), Gate::ReadyFirst));
    assert_eq!(clock.said.lock().unwrap().first(), Some(&true));
    assert_eq!(d.status(app.space).unwrap().instances.len(), 1);
    assert!(!d.may_run_unseen(app.space));
}

/// Before the first adoption nothing is known of what runs.
#[tokio::test]
async fn before_the_adoption_anything_may_run() {
    let two = Two::new();
    let h = two.hub(FakeClock::new(), DispatchOptions::default());
    assert!(h.d.may_run_unseen(SpaceId::new()) && h.d.runs_unseen());
    assert!(h.d.not_seen().adopting);
    let places = Places::default();
    let node = h.join_before_adoption(&places, None);
    let (app, _) = app_on("a");
    a_place(&node, &app).await;
    h.d.compare_places().await.unwrap();
    assert_eq!(places.of(&node.id, app.space), 1);
    h.d.adopt(Vec::new()).await.unwrap();
    h.d.compare_places().await.unwrap();
    assert_eq!(places.of(&node.id, app.space), 0);
    assert!(!h.d.may_run_unseen(SpaceId::new()) && !h.d.runs_unseen());
}
